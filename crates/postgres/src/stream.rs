//! The connection itself, before anything has a meaning.

use std::{io, pin::Pin, task::{Context, Poll}};
use tokio::{io::{AsyncRead, AsyncWrite, ReadBuf}, net::{TcpStream, UnixStream}};
use tokio_rustls::client::TlsStream;

pub enum Stream {
    Socket(UnixStream),
    Network(TcpStream),
    Encrypted(Box<TlsStream<TcpStream>>),
}

impl Stream {
    fn read(&mut self) -> &mut (dyn AsyncRead + Unpin) {
        match self {
            Stream::Socket(stream) => stream,
            Stream::Network(stream) => stream,
            Stream::Encrypted(stream) => stream,
        }
    }

    fn write(&mut self) -> &mut (dyn AsyncWrite + Unpin) {
        match self {
            Stream::Socket(stream) => stream,
            Stream::Network(stream) => stream,
            Stream::Encrypted(stream) => stream,
        }
    }
}

impl AsyncRead for Stream {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context, buffer: &mut ReadBuf) -> Poll<io::Result<()>> {
        Pin::new(self.read()).poll_read(cx, buffer)
    }
}

impl AsyncWrite for Stream {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context, bytes: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(self.write()).poll_write(cx, bytes)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<io::Result<()>> {
        Pin::new(self.write()).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<io::Result<()>> {
        Pin::new(self.write()).poll_shutdown(cx)
    }
}
