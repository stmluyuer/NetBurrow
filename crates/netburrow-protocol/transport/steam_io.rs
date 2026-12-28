//! 仅由可信客户端和配套 Relay 引用，不向协议、Hook 或注入器引入 TLS 依赖。
//!
//! tokio-rustls 的 read_io 解析失败时会尝试直接 write_io 发警报。此时 TLS 里
//! 可能还有已失效的应用帧，读者没有它的许可凭据。握手完成后，只有显式的
//! write / flush 轮询可以向 TCP 写；发生错误就丢弃整条流，不从读侧冲刷密文。
use std::{
    io::{self, IoSlice},
    pin::Pin,
    task::{Context, Poll},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
};
use tokio_rustls::TlsStream;

pub(crate) struct Wire {
    socket: TcpStream,
    writable: bool,
}

impl Wire {
    pub(crate) fn handshake(socket: TcpStream) -> Self {
        Self {
            socket,
            writable: true,
        }
    }

    fn output(&mut self) -> io::Result<Pin<&mut TcpStream>> {
        if !self.writable {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(Pin::new(&mut self.socket))
    }
}

impl AsyncRead for Wire {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_read(cx, buf)
    }
}

impl AsyncWrite for Wire {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.output()?.poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        self.output()?.poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.socket.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.output()?.poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.output()?.poll_shutdown(cx)
    }
}

pub(crate) struct Stream(TlsStream<Wire>);

impl Stream {
    pub(crate) fn authenticated(stream: impl Into<TlsStream<Wire>>) -> Self {
        let mut stream = stream.into();
        stream.get_mut().0.writable = false;
        Self(stream)
    }

    // 只在本次非阻塞轮询内借用许可，Pending 后调用方须重新核定授权和代次。
    fn writing<T>(&mut self, poll: impl FnOnce(Pin<&mut TlsStream<Wire>>) -> Poll<T>) -> Poll<T> {
        self.0.get_mut().0.writable = true;
        let result = poll(Pin::new(&mut self.0));
        self.0.get_mut().0.writable = false;
        result
    }
}

impl AsyncRead for Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.writing(|tls| tls.poll_write(cx, buf))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.writing(|tls| tls.poll_flush(cx))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        // 正常结束由上层显式写并刷新 Leave；异常关闭不再调用 TLS 的隐式 flush。
        Pin::new(&mut self.0.get_mut().0.socket).poll_shutdown(cx)
    }
}
