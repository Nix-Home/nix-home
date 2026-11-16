//! `mcu-firmware-updater` — host side of the MCU OTA protocol.
//!
//! One pass, one exit code:
//!   0 = converged (the board is running / holding the requested image)
//!   !0 = failure (the systemd unit retries the whole pass after 30 s)
//!
//! The loadable image is extracted from the firmware ELF *at runtime* — the
//! same bytes that get hashed are the bytes that get uploaded, so a stale or
//! mismatched hash is structurally impossible. See [`elf`] for the extraction
//! model (PT_LOAD segments placed at their LMA).

mod elf;

use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use firmware_update_messages::{decode, encode, MAX_FRAME_SIZE, MAX_IMAGE_SIZE, Request, Response, Reason, UPDATE_PORT};
use sha2::{Digest, Sha256};

/// Connection retries at the start of a pass (NetworkManager may still be
/// settling the USB-Ethernet interface after a deploy).
const CONNECT_RETRIES: u32 = 3;
const CONNECT_RETRY_WAIT: Duration = Duration::from_secs(10);

/// Max wait between sending a request and receiving its reply.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// After the app stages an update (or after Reboot), how long to wait for the
/// board to come back on the other side (reset + USB re-enumeration + boot).
const RESYNC_WAIT: Duration = Duration::from_secs(120);
/// After Switch, how long to wait for the board to boot into the new image.
const VERIFY_WAIT: Duration = Duration::from_secs(60);

/// Progress reporting cadence during the raw upload stream.
const PROGRESS_STEP: usize = 16 * 1024;

const RECOVERY_HINT_DEFAULT: &str = "recovery requires SWD (probe-rs)";

struct Args {
    firmware_dir: PathBuf,
    address: IpAddr,
    port: u16,
    hint: Option<String>,
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(msg) => {
            eprintln!("error: {msg}");
            return ExitCode::FAILURE;
        }
    };

    let outcome = run(&args);
    match outcome {
        Ok(summary) => {
            eprintln!("{summary}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("FAILED: {e}");
            if let Some(hint) = &args.hint {
                eprintln!("recovery hint: {hint}");
            } else {
                eprintln!("recovery hint: {RECOVERY_HINT_DEFAULT}");
            }
            ExitCode::FAILURE
        }
    }
}

fn parse_args() -> Result<Args, String> {
    let mut firmware_dir = None;
    let mut address = None;
    let mut port: Option<u16> = None;
    let mut hint = None;

    let mut it = env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut value = || it.next().ok_or_else(|| "missing value for {flag}".to_string());
        match flag.as_str() {
            "--firmware" => firmware_dir = Some(PathBuf::from(value()?)),
            "--address" => {
                let s = value()?;
                address = Some(s.parse().map_err(|_| format!("bad address: {s}"))?);
            }
            "--port" => port = Some(value()?.parse().map_err(|_| format!("bad port: {flag}"))?),
            "--swd-recovery-hint" => hint = Some(value()?),
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    Ok(Args {
        firmware_dir: firmware_dir.ok_or("--firmware <dir> is required")?,
        address: address.ok_or("--address <ip> is required")?,
        port: port.unwrap_or(UPDATE_PORT),
        hint,
    })
}

/// Find the exactly-one-ELF rule in `dir`: it must contain a single regular
/// file, and that file must be an ELF with loadable segments.
fn load_image(dir: &Path) -> Result<(Vec<u8>, [u8; 32]), String> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))? {
        let entry = entry.map_err(|e| e.to_string())?;
        if entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            files.push(entry.path());
        }
    }
    if files.len() != 1 {
        return Err(format!("expected exactly one file in {}, found {}", dir.display(), files.len()));
    }

    let data = fs::read(&files[0]).map_err(|e| format!("cannot read {}: {e}", files[0].display()))?;
    let image = elf::extract(&data).map_err(|e| format!("{} is not usable: {e}", files[0].display()))?;

    if image.bytes.len() as u32 > MAX_IMAGE_SIZE {
        return Err(format!(
            "image is {} bytes, larger than the ACTIVE slot ({MAX_IMAGE_SIZE} bytes)",
            image.bytes.len()
        ));
    }

    let hash = Sha256::digest(&image.bytes).into();
    Ok((image.bytes, hash))
}

fn run(args: &Args) -> Result<String, String> {
    let (bytes, expected) = load_image(&args.firmware_dir)?;
    eprintln!(
        "firmware image: {} bytes, sha256 {}",
        bytes.len(),
        hex(&expected)
    );

    let addr = SocketAddr::new(args.address, args.port);

    // -- 1. Ask what the board is running -------------------------------
    let mut stream = connect_with_retries(addr)?;
    let board = ask_hash(&mut stream).map_err(|e| format!("board at {addr}: {e}"))?;

    match &board {
        BoardState::App { hash, .. } if *hash == expected => {
            return Ok(format!("already converged: board is running the requested image ({})", hex(&expected)));
        }
        BoardState::Dfu { hash, .. } if hash.as_ref() == Some(&expected) => {
            // Hang-recovery path: the watchdog dropped the board into DFU but the
            // image is still valid. Reset it back to the app — no upload needed.
            eprintln!("board is in DFU mode with a valid, matching image (watchdog recovery) — sending Reboot");
            send_frame(&mut stream, &Request::Reboot)?;
            let reply = recv_frame::<Response>(&mut stream)?;
            if !matches!(reply, Response::Ok) {
                return Err(format!("board refused Reboot: {reply:?}"));
            }
            wait_for_app(addr, expected, RESYNC_WAIT)?;
            return Ok(format!("converged via Reboot: board is running the requested image ({})", hex(&expected)));
        }
        _ => {}
    }

    // -- 2. Get the board into DFU mode ---------------------------------
    let already_in_dfu = matches!(board, BoardState::Dfu { .. });
    if !already_in_dfu {
        eprintln!("board is running a different image — requesting update mode");
        send_frame(&mut stream, &Request::EnterUpdateMode { expected_hash: expected })?;
        let reply = recv_frame::<Response>(&mut stream)?;
        match reply {
            Response::Ok => {} // board resets into DFU now
            Response::Failure(Reason::Unsupported) => {
                eprintln!("board reports it is already in DFU mode");
            }
            other => return Err(format!("board refused EnterUpdateMode: {other:?}")),
        }
        wait_for_dfu(addr, RESYNC_WAIT)?;
    }

    // -- 3. Upload + commit ----------------------------------------------
    // Fresh connection: the board reset (or was already in DFU), so anything
    // earlier is dead. The upload and the Switch ride the same socket — the
    // bootloader's per-connection session handles both in order.
    drop(stream);
    let mut stream = connect_with_retries(addr)?;

    eprintln!("uploading {} bytes", bytes.len());
    send_frame(&mut stream, &Request::Upload { total_size: bytes.len() as u32 })?;
    let mut written = 0usize;
    for chunk in bytes.chunks(PROGRESS_STEP) {
        stream
            .write_all(chunk)
            .map_err(|e| format!("raw upload stream failed: {e}"))?;
        written += chunk.len();
        eprintln!("uploaded {written}/{} bytes", bytes.len());
    }
    eprintln!("upload complete — requesting commit");

    send_frame(&mut stream, &Request::Switch { expected_hash: expected })?;
    let reply = recv_frame::<Response>(&mut stream)?;
    match reply {
        Response::Ok => {} // board verifies, commits BootState, resets
        other => return Err(format!("board refused commit: {other:?}")),
    }

    wait_for_app(addr, expected, VERIFY_WAIT)?;
    Ok(format!("update complete: board is running the new image ({})", hex(&expected)))
}

/// What a `Hash` query reveals about the board's current mode.
#[derive(Debug)]
enum BoardState {
    /// An application is running (served by the app).
    App { hash: [u8; 32] },
    /// The bootloader is in DFU mode. `hash` is the stored valid image, if any;
    /// `None` means the board answered `Failure(NoValidImage)`.
    Dfu { hash: Option<[u8; 32]> },
}

/// One Hash round-trip on a live connection.
fn ask_hash(stream: &mut TcpStream) -> Result<BoardState, String> {
    send_frame(stream, &Request::Hash)?;
    match recv_frame::<Response>(stream)? {
        Response::Hash { hash, image_len, dfu_active } => {
            if dfu_active {
                Ok(BoardState::Dfu { hash: Some(hash) })
            } else {
                eprintln!("board reports running an image of {image_len} bytes (sha256 {})", hex(&hash));
                Ok(BoardState::App { hash })
            }
        }
        // Bootloader in DFU mode with no valid image stored.
        Response::Failure(Reason::NoValidImage) => Ok(BoardState::Dfu { hash: None }),
        other => Err(format!("unexpected reply to Hash: {other:?}")),
    }
}

/// Poll (fresh connection each time — the board resets between states) until
/// `board_is()` succeeds or the deadline passes.
fn wait_for<F>(what: &str, addr: SocketAddr, timeout: Duration, mut board_is: F) -> Result<(), String>
where
    F: FnMut(&mut TcpStream) -> Result<bool, String>,
{
    let deadline = Instant::now() + timeout;
    loop {
        match connect(addr) {
            Ok(mut stream) => match board_is(&mut stream) {
                Ok(true) => return Ok(()),
                Ok(false) => {} // right board, wrong state — keep waiting
                Err(e) => eprintln!("poll error while waiting for {what}: {e}"),
            },
            Err(e) => eprintln!("board not reachable while waiting for {what}: {e}"),
        }
        if Instant::now() >= deadline {
            return Err(format!("timed out waiting for {what} ({timeout:?})"));
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn wait_for_dfu(addr: SocketAddr, timeout: Duration) -> Result<(), String> {
    eprintln!("waiting for the board to enter DFU mode");
    wait_for("DFU mode", addr, timeout, |stream| match ask_hash(stream)? {
        BoardState::Dfu { .. } => Ok(true),
        BoardState::App { hash } => {
            eprintln!("board came back in the app (sha256 {})", hex(&hash));
            Ok(false)
        }
    })?;
    eprintln!("board is in DFU mode");
    Ok(())
}

fn wait_for_app(addr: SocketAddr, expected: [u8; 32], timeout: Duration) -> Result<(), String> {
    eprintln!("waiting for the board to boot into the requested image");
    wait_for("app with matching hash", addr, timeout, |stream| match ask_hash(stream)? {
        BoardState::App { hash } => Ok(hash == expected),
        BoardState::Dfu { .. } => Ok(false),
    })?;
    Ok(())
}

fn connect(addr: SocketAddr) -> Result<TcpStream, std::io::Error> {
    let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(READ_TIMEOUT))?;
    Ok(stream)
}

/// First connection of a pass: retry while the link (or the board) settles.
fn connect_with_retries(addr: SocketAddr) -> Result<TcpStream, String> {
    let mut last_err = None;
    for attempt in 1..=CONNECT_RETRIES {
        match connect(addr) {
            Ok(s) => return Ok(s),
            Err(e) => {
                eprintln!("connect attempt {attempt}/{CONNECT_RETRIES} to {addr} failed: {e}");
                last_err = Some(e);
                if attempt < CONNECT_RETRIES {
                    std::thread::sleep(CONNECT_RETRY_WAIT);
                }
            }
        }
    }
    Err(format!("could not reach the board at {addr}: {}", last_err.unwrap()))
}

/// Send one framed message: `[len: u8][postcard payload]`.
fn send_frame<T: serde::Serialize>(stream: &mut TcpStream, msg: &T) -> Result<(), String> {
    let mut buf = [0u8; MAX_FRAME_SIZE + 1];
    let n = encode(msg, &mut buf).map_err(|e| e.to_string())?;
    stream.write_all(&buf[..n]).map_err(|e| format!("write failed: {e}"))
}

/// Receive one framed message.
fn recv_frame<T>(stream: &mut TcpStream) -> Result<T, String>
where
    T: for<'de> serde::Deserialize<'de>,
{
    let mut len = [0u8; 1];
    stream.read_exact(&mut len).map_err(|e| format!("read failed waiting for frame: {e}"))?;
    if (len[0] as usize) > MAX_FRAME_SIZE {
        return Err(format!("frame too large: {} bytes", len[0]));
    }
    let mut payload = vec![0u8; len[0] as usize];
    stream.read_exact(&mut payload).map_err(|e| format!("read failed mid-frame: {e}"))?;
    decode(&payload).map_err(|e| e.to_string())
}

fn hex(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for byte in b {
        s.push_str(&format!("{byte:02x}"));
    }
    s
}
