use defmt::Format;
use embassy_net::tcp::TcpSocket;
use embassy_time::Duration;
use embedded_io_async::{Read as _, Write as _};

use firmware_update_messages::{decode, encode, MAX_FRAME_SIZE};

use crate::MTU;

#[derive(Debug)]
pub enum Error {
    Net(embassy_net::tcp::Error),
    Accept(embassy_net::tcp::AcceptError),
    /// Read/write I/O failure (peer reset, timeout, or unexpected EOF).
    Io,
    Framing(firmware_update_messages::Error),
    FrameTooLarge,
}

// Manual impl: the `Net` and `Framing` variants hold errors from crates that pin
// defmt 0.3 (embassy-net 0.7 / postcard 1.1), whose `Format` impls are invisible
// to this crate's defmt 1.x, so we print variant-level detail only.
impl Format for Error {
    fn format(&self, f: defmt::Formatter<'_>) {
        match self {
            Error::Net(_) => defmt::write!(f, "tcp error"),
            Error::Accept(_) => defmt::write!(f, "accept error"),
            Error::Io => defmt::write!(f, "io error"),
            Error::Framing(e) => defmt::write!(f, "framing: {}", e),
            Error::FrameTooLarge => defmt::write!(f, "message larger than {} bytes", MAX_FRAME_SIZE),
        }
    }
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Error::Net(_) => write!(f, "tcp error"),
            Error::Accept(_) => write!(f, "accept error"),
            Error::Io => write!(f, "io error"),
            Error::Framing(e) => write!(f, "{e}"),
            Error::FrameTooLarge => write!(f, "message larger than {MAX_FRAME_SIZE} bytes"),
        }
    }
}

/// A framed connection (one length-prefix byte + postcard payload) over a TCP socket.
///
/// The framing bytes are shared with the host-side updater through
/// `firmware_update_messages::encode`/`decode`.
pub struct FramedConn<'d> {
    socket: TcpSocket<'d>,
    frame: [u8; MAX_FRAME_SIZE + 1],
}

impl<'d> FramedConn<'d> {
    /// `rx`/`tx` must live at least as long as this connection (make them `'static` when
    /// using [`serve`]).
    pub fn new(stack: embassy_net::Stack<'d>, rx: &'d mut [u8; MTU], tx: &'d mut [u8; MTU]) -> Self {
        let mut socket = TcpSocket::new(stack, rx, tx);
        // A peer that stalls mid-message is treated as a dead session; `serve` re-arms.
        socket.set_timeout(Some(Duration::from_secs(10)));
        socket.set_keep_alive(Some(Duration::from_secs(5)));
        Self {
            socket,
            frame: [0u8; MAX_FRAME_SIZE + 1],
        }
    }

    /// Wait for a new connection on `port`. Errors on timeout — [`serve`] re-arms.
    pub async fn accept(&mut self, port: u16) -> Result<(), Error> {
        self.socket.accept(port).await.map_err(Error::Accept)
    }

    pub async fn recv_msg<T>(&mut self) -> Result<T, Error>
    where
        T: for<'de> serde::Deserialize<'de>,
    {
        // Read through `self.socket` inline: method calls can't split `self` into two
        // disjoint field borrows, but direct field access in this body can.
        let mut len = [0u8; 1];
        self.socket.read_exact(&mut len).await.map_err(|_| Error::Io)?;
        let n = len[0] as usize;
        if n > MAX_FRAME_SIZE {
            return Err(Error::FrameTooLarge);
        }
        self.socket.read_exact(&mut self.frame[..n]).await.map_err(|_| Error::Io)?;
        decode(&self.frame[..n]).map_err(Error::Framing)
    }

    pub async fn send_msg<T: serde::Serialize>(&mut self, msg: &T) -> Result<(), Error> {
        let n = encode(msg, &mut self.frame).map_err(Error::Framing)?;
        self.socket.write_all(&self.frame[..n]).await.map_err(Error::Net)?;
        Ok(())
    }

    /// Raw (unframed) read — used for the firmware upload stream and framed reads alike.
    pub async fn read_exact_raw(&mut self, buf: &mut [u8]) -> Result<(), Error> {
        // `ReadExactError` wraps the socket error or signals an unexpected EOF; both
        // end the session, so collapse them.
        self.socket.read_exact(buf).await.map_err(|_| Error::Io)
    }

    /// Tear down after a session ends (mirrors billy5's control-node shutdown pattern).
    pub async fn finish(&mut self) {
        self.socket.abort();
        let _ = self.socket.flush().await;
    }
}

// Re-arm idiom for terminal update/DFU services: a handler closure can't be generic
// over a borrow-dependent future in current Rust, so each binary owns its accept loop
// directly (see the bootloader's `main`):
//
//     loop {
//         if conn.accept(port).await.is_ok() {
//             session(&mut conn, &mut device_state).await;
//         }
//         conn.finish().await; // drop dead socket state before accepting again
//     }
