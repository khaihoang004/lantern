use std::future::Future;
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};

use axum::serve::Listener;
use lantern_net::interfaces::list_ranked_interfaces;
use openssl::asn1::Asn1Time;
use openssl::bn::BigNum;
use openssl::hash::MessageDigest;
use openssl::nid::Nid;
use openssl::pkey::PKey;
use openssl::rsa::Rsa;
use openssl::ssl::{ErrorCode, Ssl, SslAcceptor, SslConnector, SslMethod, SslOptions};
use openssl::x509::extension::SubjectAlternativeName;
use openssl::x509::{X509NameBuilder, X509};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};

struct TokioTcpSync {
    inner: TcpStream,
    cx_ptr: usize,
}

impl TokioTcpSync {
    fn new(inner: TcpStream) -> Self {
        Self { inner, cx_ptr: 0 }
    }

    fn with_cx<F, R>(&mut self, cx: &mut Context<'_>, f: F) -> R
    where
        F: FnOnce(&mut Self) -> R,
    {
        self.cx_ptr = (cx as *mut Context<'_>) as usize;
        let out = f(self);
        self.cx_ptr = 0;
        out
    }

    fn cx_mut(&mut self) -> Option<&mut Context<'_>> {
        if self.cx_ptr == 0 {
            None
        } else {
            Some(unsafe { &mut *(self.cx_ptr as *mut Context<'_>) })
        }
    }
}

impl Read for TokioTcpSync {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(cx) = (unsafe { (self.cx_ptr as *mut Context<'_>).as_mut() }) else {
            return Err(io::Error::from(io::ErrorKind::WouldBlock));
        };
        loop {
            match self.inner.poll_read_ready(cx) {
                Poll::Pending => return Err(io::Error::from(io::ErrorKind::WouldBlock)),
                Poll::Ready(Err(e)) => return Err(e),
                Poll::Ready(Ok(())) => match self.inner.try_read(buf) {
                    Ok(n) => return Ok(n),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                    Err(e) => return Err(e),
                },
            }
        }
    }
}

impl Write for TokioTcpSync {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let Some(cx) = (unsafe { (self.cx_ptr as *mut Context<'_>).as_mut() }) else {
            return Err(io::Error::from(io::ErrorKind::WouldBlock));
        };
        loop {
            match self.inner.poll_write_ready(cx) {
                Poll::Pending => return Err(io::Error::from(io::ErrorKind::WouldBlock)),
                Poll::Ready(Err(e)) => return Err(e),
                Poll::Ready(Ok(())) => match self.inner.try_write(buf) {
                    Ok(n) => return Ok(n),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                    Err(e) => return Err(e),
                },
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        let _ = self.cx_mut();
        Ok(())
    }
}

enum SslState {
    Accepting(openssl::ssl::SslStream<TokioTcpSync>),
    Connecting(openssl::ssl::SslStream<TokioTcpSync>),
    Ready(openssl::ssl::SslStream<TokioTcpSync>),
    Broken,
}

pub struct AsyncTlsStream {
    state: SslState,
}

impl AsyncTlsStream {
    pub fn connect_client(tcp: TcpStream, sni_host: &str) -> io::Result<Self> {
        let _ = tcp.set_nodelay(true);
        let connector = build_client_tls_connector()
            .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
        let mut conf = connector
            .configure()
            .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;
        conf.set_verify_hostname(true);
        let mut ssl = conf
            .into_ssl(sni_host)
            .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;
        let _ = ssl.set_hostname(sni_host);
        let sync = TokioTcpSync::new(tcp);
        match openssl::ssl::SslStream::new(ssl, sync) {
            Ok(s) => Ok(Self {
                state: SslState::Connecting(s),
            }),
            Err(e) => Err(io::Error::new(io::ErrorKind::Other, e.to_string())),
        }
    }

    fn from_tcp(tcp: TcpStream, ssl: Ssl) -> Self {
        let _ = tcp.set_nodelay(true);
        let sync = TokioTcpSync::new(tcp);
        match openssl::ssl::SslStream::new(ssl, sync) {
            Ok(s) => Self {
                state: SslState::Accepting(s),
            },
            Err(_) => Self { state: SslState::Broken },
        }
    }

    fn poll_handshake(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.state {
            SslState::Ready(_) => Poll::Ready(Ok(())),
            SslState::Broken => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "TLS stream broken",
            ))),
            SslState::Connecting(_) => {
                let SslState::Connecting(mut stream) = std::mem::replace(&mut self.state, SslState::Broken) else {
                    unreachable!();
                };
                stream.get_mut().cx_ptr = (cx as *mut Context<'_>) as usize;
                let res = stream.connect();
                stream.get_mut().cx_ptr = 0;
                match res {
                    Ok(()) => {
                        self.state = SslState::Ready(stream);
                        Poll::Ready(Ok(()))
                    }
                    Err(e) if matches!(e.code(), ErrorCode::WANT_READ | ErrorCode::WANT_WRITE) => {
                        self.state = SslState::Connecting(stream);
                        Poll::Pending
                    }
                    Err(e) => {
                        self.state = SslState::Broken;
                        Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::ConnectionAborted,
                            format!("TLS client handshake error: {e}"),
                        )))
                    }
                }
            }
            SslState::Accepting(_) => {
                let SslState::Accepting(mut stream) = std::mem::replace(&mut self.state, SslState::Broken) else {
                    unreachable!();
                };
                stream.get_mut().cx_ptr = (cx as *mut Context<'_>) as usize;
                let res = stream.accept();
                stream.get_mut().cx_ptr = 0;
                match res {
                    Ok(()) => {
                        self.state = SslState::Ready(stream);
                        Poll::Ready(Ok(()))
                    }
                    Err(e) if matches!(e.code(), ErrorCode::WANT_READ | ErrorCode::WANT_WRITE) => {
                        self.state = SslState::Accepting(stream);
                        Poll::Pending
                    }
                    Err(e) => {
                        self.state = SslState::Broken;
                        Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::ConnectionAborted,
                            format!("TLS handshake error: {e}"),
                        )))
                    }
                }
            }
        }
    }
}

impl AsyncRead for AsyncTlsStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if let Poll::Pending = self.poll_handshake(cx)? {
            return Poll::Pending;
        }
        let SslState::Ready(stream) = &mut self.state else {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "TLS not ready",
            )));
        };
        let dst = buf.initialize_unfilled();
        let res = stream.get_mut().with_cx(cx, |_| {});
        let _ = res;
        stream.get_mut().cx_ptr = (cx as *mut Context<'_>) as usize;
        let r = stream.read(dst);
        stream.get_mut().cx_ptr = 0;
        match r {
            Ok(n) => {
                buf.advance(n);
                Poll::Ready(Ok(()))
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Poll::Pending,
            Err(e) => Poll::Ready(Err(e)),
        }
    }
}

impl AsyncWrite for AsyncTlsStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if let Poll::Pending = self.poll_handshake(cx)? {
            return Poll::Pending;
        }
        let SslState::Ready(stream) = &mut self.state else {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "TLS not ready",
            )));
        };
        stream.get_mut().cx_ptr = (cx as *mut Context<'_>) as usize;
        let w = stream.write(buf);
        stream.get_mut().cx_ptr = 0;
        match w {
            Ok(n) => Poll::Ready(Ok(n)),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Poll::Pending,
            Err(e) => Poll::Ready(Err(e)),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let SslState::Ready(stream) = &mut self.state {
            stream.get_mut().cx_ptr = (cx as *mut Context<'_>) as usize;
            let f = stream.flush();
            stream.get_mut().cx_ptr = 0;
            return match f {
                Ok(()) => Poll::Ready(Ok(())),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => Poll::Pending,
                Err(e) => Poll::Ready(Err(e)),
            };
        }
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let SslState::Ready(stream) = &mut self.state {
            stream.get_mut().cx_ptr = (cx as *mut Context<'_>) as usize;
            let s = stream.shutdown();
            stream.get_mut().cx_ptr = 0;
            return match s {
                Ok(_) => Poll::Ready(Ok(())),
                Err(e) => match e.into_io_error() {
                    Ok(ioe) if ioe.kind() == io::ErrorKind::WouldBlock => Poll::Pending,
                    _ => Poll::Ready(Ok(())),
                },
            };
        }
        Poll::Ready(Ok(()))
    }
}

pub struct TlsListener {
    inner: TcpListener,
    acceptor: SslAcceptor,
}

impl TlsListener {
    pub fn new(inner: TcpListener) -> anyhow::Result<Self> {
        let rsa = Rsa::generate(2048)?;
        let pkey = PKey::from_rsa(rsa)?;
        let mut name = X509NameBuilder::new()?;
        name.append_entry_by_nid(Nid::COMMONNAME, "Lantern Stream Web")?;
        let name = name.build();

        let mut builder = X509::builder()?;
        builder.set_version(2)?;
        let mut serial = BigNum::new()?;
        serial.rand(64, openssl::bn::MsbOption::MAYBE_ZERO, false)?;
        let asn1_serial = serial.to_asn1_integer()?;
        builder.set_serial_number(&asn1_serial)?;
        builder.set_subject_name(&name)?;
        builder.set_issuer_name(&name)?;
        builder.set_pubkey(&pkey)?;
        let nb = Asn1Time::days_from_now(0)?;
        let na = Asn1Time::days_from_now(3650)?;
        builder.set_not_before(&nb)?;
        builder.set_not_after(&na)?;

        let mut san = SubjectAlternativeName::new();
        san.dns("localhost").ip("127.0.0.1");
        for iface in list_ranked_interfaces() {
            if !iface.ip.is_loopback() {
                san.ip(&iface.ip.to_string());
            }
        }
        let ctx = builder.x509v3_context(None, None);
        let ext = san.build(&ctx)?;
        builder.append_extension(ext)?;
        builder.sign(&pkey, MessageDigest::sha256())?;
        let cert = builder.build();

        let mut acc = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls_server())?;
        acc.set_private_key(&pkey)?;
        acc.set_certificate(&cert)?;
        acc.check_private_key()?;
        Ok(Self {
            inner,
            acceptor: acc.build(),
        })
    }
}

impl Listener for TlsListener {
    type Io = AsyncTlsStream;
    type Addr = SocketAddr;

    fn accept(&mut self) -> impl Future<Output = (Self::Io, Self::Addr)> + Send {
        async move {
            loop {
                match self.inner.accept().await {
                    Ok((tcp, addr)) => {
                        if let Ok(ssl) = Ssl::new(self.acceptor.context()) {
                            return (AsyncTlsStream::from_tcp(tcp, ssl), addr);
                        }
                    }
                    Err(_) => {
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

pub(crate) fn build_client_tls_connector() -> Result<SslConnector, String> {
    let mut builder = SslConnector::builder(SslMethod::tls())
        .map_err(|e| format!("TLS builder error: {e}"))?;
    builder.set_options(SslOptions::IGNORE_UNEXPECTED_EOF);
    configure_system_ca_roots(&mut builder);
    Ok(builder.build())
}

fn configure_system_ca_roots(builder: &mut openssl::ssl::SslConnectorBuilder) {
    if let Ok(path) = std::env::var("SSL_CERT_FILE") {
        let trimmed = path.trim();
        if !trimmed.is_empty() && std::path::Path::new(trimmed).is_file() {
            let _ = builder.set_ca_file(trimmed);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for candidate in ["cacert.pem", "cert.pem"] {
                let p = dir.join(candidate);
                if p.is_file() {
                    let _ = builder.set_ca_file(&p);
                    break;
                }
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        let _ = load_windows_root_certs(builder);
    }
}

#[cfg(target_os = "windows")]
fn load_windows_root_certs(builder: &mut openssl::ssl::SslConnectorBuilder) -> usize {
    use core::ffi::c_void;

    #[repr(C)]
    struct CertContext {
        dw_cert_encoding_type: u32,
        pb_cert_encoded: *const u8,
        cb_cert_encoded: u32,
        _p_cert_info: *const c_void,
        _h_cert_store: *mut c_void,
    }

    #[link(name = "crypt32")]
    extern "system" {
        fn CertOpenSystemStoreA(h_prov: usize, sz_subsystem_protocol: *const u8) -> *mut c_void;
        fn CertEnumCertificatesInStore(
            h_cert_store: *mut c_void,
            p_prev_cert_context: *const CertContext,
        ) -> *const CertContext;
        fn CertCloseStore(h_cert_store: *mut c_void, dw_flags: u32) -> i32;
    }

    let mut loaded = 0usize;
    unsafe {
        let store = CertOpenSystemStoreA(0, b"ROOT\0".as_ptr());
        if store.is_null() {
            return 0;
        }
        let mut prev: *const CertContext = core::ptr::null();
        loop {
            let ctx = CertEnumCertificatesInStore(store, prev);
            if ctx.is_null() {
                break;
            }
            prev = ctx;
            let rec = &*ctx;
            if (rec.dw_cert_encoding_type & 1) != 0
                && !rec.pb_cert_encoded.is_null()
                && rec.cb_cert_encoded > 0
            {
                let der = core::slice::from_raw_parts(
                    rec.pb_cert_encoded,
                    rec.cb_cert_encoded as usize,
                );
                if let Ok(x509) = openssl::x509::X509::from_der(der) {
                    if builder.cert_store_mut().add_cert(x509).is_ok() {
                        loaded += 1;
                    }
                }
            }
        }
        let _ = CertCloseStore(store, 0);
    }
    loaded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_client_tls_connector_succeeds() {
        let connector = build_client_tls_connector();
        assert!(connector.is_ok());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn loads_windows_root_ca_certs() {
        let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
        let loaded = load_windows_root_certs(&mut builder);
        assert!(loaded > 0, "expected Windows ROOT store to contain CA certificates");
    }
}
