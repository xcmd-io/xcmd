//! The connection to a server: TCP, or on Windows a named pipe (a local
//! server's, which works where TCP/IP is turned off, as in a new SQL
//! Server Express), or through an SSH server.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use futures_util::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};
use xcmd_plugin_kit::ssh::{tunnel::Stream, Client};

pub enum Link {
    Tcp(Compat<TcpStream>),
    #[cfg(windows)]
    Pipe(Compat<tokio::net::windows::named_pipe::NamedPipeClient>),
    /// With the connection to the SSH server, which lasts as long.
    Ssh(Compat<Box<dyn Stream>>, #[allow(dead_code)] Arc<Client>),
}

impl Link {
    pub fn tcp(stream: TcpStream) -> Link {
        Link::Tcp(stream.compat_write())
    }

    pub fn ssh(stream: Box<dyn Stream>, client: Arc<Client>) -> Link {
        Link::Ssh(stream.compat_write(), client)
    }
}

/// Opens named pipe `path` (`\\.\pipe\sql\query`), waiting a little while
/// the server is busy answering others.
#[cfg(windows)]
pub async fn pipe(path: &str) -> io::Result<Link> {
    use tokio::net::windows::named_pipe::ClientOptions;
    const ERROR_PIPE_BUSY: i32 = 231;
    let mut tries = 0;
    loop {
        match ClientOptions::new().open(path) {
            Ok(client) => return Ok(Link::Pipe(client.compat_write())),
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && tries < 40 => {
                tries += 1;
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(not(windows))]
pub async fn pipe(_path: &str) -> io::Result<Link> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "Named pipes work only on Windows"))
}

impl AsyncRead for Link {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Link::Tcp(s) => Pin::new(s).poll_read(cx, buf),
            Link::Ssh(s, _) => Pin::new(s).poll_read(cx, buf),
            #[cfg(windows)]
            Link::Pipe(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Link {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Link::Tcp(s) => Pin::new(s).poll_write(cx, buf),
            Link::Ssh(s, _) => Pin::new(s).poll_write(cx, buf),
            #[cfg(windows)]
            Link::Pipe(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Link::Tcp(s) => Pin::new(s).poll_flush(cx),
            Link::Ssh(s, _) => Pin::new(s).poll_flush(cx),
            #[cfg(windows)]
            Link::Pipe(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Link::Tcp(s) => Pin::new(s).poll_close(cx),
            Link::Ssh(s, _) => Pin::new(s).poll_close(cx),
            #[cfg(windows)]
            Link::Pipe(s) => Pin::new(s).poll_close(cx),
        }
    }
}
