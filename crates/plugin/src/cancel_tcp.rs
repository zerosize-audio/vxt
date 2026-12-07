//! A TCP layer for ureq that the update check can cancel from another thread, on every OS.
//!
//! ureq's `Agent::shutdown` ends in `TcpStream::shutdown`, which on Windows does not wake a `recv`
//! already blocked on the check thread: the check then runs on until its timeout, and the last
//! plugin instance's drop waits for it. Here the socket is non-blocking. Reads and writes that
//! would block wait in slices of [`SLICE`], checking a cancel flag between them, so a cancelled
//! check ends within a slice. The overall timeouts ureq hands down are kept as they are.
//!
//! Only the connect itself blocks (`TcpStream::connect_timeout`), within the connect budget ureq
//! gives it; the update check caps that budget (see `update::CONNECT_TIMEOUT`).
//!
//! The connector sits where ureq's `TcpConnector` sits in its default chain: after the CONNECT
//! proxy connector and before TLS, so the TLS handshake and the HTTP exchange both run through it.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, Either, LazyBuffers, NextTimeout, ShutdownHandle, Transport,
};
use ureq::{Error, Timeout};

/// The longest a cancelled check waits before it notices.
const SLICE: Duration = Duration::from_millis(10);

/// The error a cancelled check ends with.
fn cancelled() -> Error {
    Error::Io(io::Error::new(io::ErrorKind::ConnectionAborted, "the update check was cancelled"))
}

/// When `timeout` runs out, counted from now; `None` when it never does.
fn deadline_of(timeout: &NextTimeout) -> Option<Instant> {
    if timeout.after.is_not_happening() {
        None
    } else {
        Instant::now().checked_add(*timeout.after)
    }
}

/// Opens [`PolledTcp`] connections. `cancel` is shared with whoever may cancel the check.
#[derive(Debug)]
pub(crate) struct CancellableTcp {
    cancel: Arc<AtomicBool>,
}

impl CancellableTcp {
    pub(crate) fn new(cancel: Arc<AtomicBool>) -> Self {
        Self { cancel }
    }
}

impl<In: Transport> Connector<In> for CancellableTcp {
    type Out = Either<In, PolledTcp>;

    fn connect(&self, details: &ConnectionDetails, chained: Option<In>) -> Result<Option<Self::Out>, Error> {
        // A proxy connector before this one already made the connection.
        if let Some(transport) = chained {
            return Ok(Some(Either::A(transport)));
        }
        let stream = connect(&details.addrs, &details.timeout, &self.cancel)?;
        if details.config.no_delay() {
            stream.set_nodelay(true)?;
        }
        stream.set_nonblocking(true)?;
        let stream = Arc::new(stream);
        // `Agent::shutdown` still shuts the socket down too.
        (details.register_shutdown)(Arc::downgrade(&stream) as Weak<dyn ShutdownHandle>)?;
        let buffers = LazyBuffers::new(details.config.input_buffer_size(), details.config.output_buffer_size());
        Ok(Some(Either::B(PolledTcp { stream, buffers, cancel: Arc::clone(&self.cancel) })))
    }
}

/// Connect to the first address that answers, all of them within `timeout`. The time left is
/// shared among the addresses still to try.
fn connect(addrs: &[SocketAddr], timeout: &NextTimeout, cancel: &AtomicBool) -> Result<TcpStream, Error> {
    let deadline = deadline_of(timeout);
    let mut last = None;
    for (i, addr) in addrs.iter().enumerate() {
        if cancel.load(Ordering::Acquire) {
            return Err(cancelled());
        }
        let attempt = match deadline {
            None => TcpStream::connect(addr),
            Some(deadline) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(Error::Timeout(timeout.reason));
                }
                let remaining = u32::try_from(addrs.len() - i).unwrap_or(u32::MAX);
                let per_addr = (left / remaining).max(Duration::from_millis(10)).min(left);
                TcpStream::connect_timeout(addr, per_addr)
            }
        };
        match attempt {
            Ok(stream) => return Ok(stream),
            Err(e) if e.kind() == io::ErrorKind::TimedOut || e.kind() == io::ErrorKind::WouldBlock => {
                last = Some(Error::Timeout(timeout.reason));
            }
            Err(e) => last = Some(Error::Io(e)),
        }
    }
    Err(last.unwrap_or_else(|| Error::Io(io::Error::new(io::ErrorKind::ConnectionRefused, "no address to connect to"))))
}

/// A non-blocking TCP connection whose waits notice a cancel within [`SLICE`].
#[derive(Debug)]
pub(crate) struct PolledTcp {
    stream: Arc<TcpStream>,
    buffers: LazyBuffers,
    cancel: Arc<AtomicBool>,
}

impl PolledTcp {
    /// Wait one slice for the socket, unless cancelled or past `deadline` (then the error).
    fn pause(&self, deadline: Option<Instant>, reason: Timeout) -> Result<(), Error> {
        if self.cancel.load(Ordering::Acquire) {
            return Err(cancelled());
        }
        let slice = match deadline {
            None => SLICE,
            Some(deadline) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(Error::Timeout(reason));
                }
                left.min(SLICE)
            }
        };
        std::thread::sleep(slice);
        Ok(())
    }
}

impl Transport for PolledTcp {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), Error> {
        let timeout = timeout.for_write();
        let deadline = deadline_of(&timeout);
        let mut sent = 0;
        while sent < amount {
            if self.cancel.load(Ordering::Acquire) {
                return Err(cancelled());
            }
            let output = &self.buffers.output()[sent..amount];
            match (&*self.stream).write(output) {
                Ok(0) => return Err(Error::Io(io::ErrorKind::WriteZero.into())),
                Ok(n) => sent += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => self.pause(deadline, timeout.reason)?,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(Error::Io(e)),
            }
        }
        Ok(())
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, Error> {
        let timeout = timeout.for_read();
        let deadline = deadline_of(&timeout);
        loop {
            if self.cancel.load(Ordering::Acquire) {
                return Err(cancelled());
            }
            let input = self.buffers.input_append_buf();
            match (&*self.stream).read(input) {
                Ok(n) => {
                    self.buffers.input_appended(n);
                    return Ok(n > 0);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => self.pause(deadline, timeout.reason)?,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(Error::Io(e)),
            }
        }
    }

    /// Open when nothing is waiting to be read and the peer has not closed (as ureq's own check).
    fn is_open(&mut self) -> bool {
        let mut probe = [0u8; 1];
        matches!(self.stream.peek(&mut probe), Err(e) if e.kind() == io::ErrorKind::WouldBlock)
    }
}
