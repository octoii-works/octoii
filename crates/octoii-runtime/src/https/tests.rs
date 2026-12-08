use std::{convert::Infallible, future::Future, sync::Arc};

use hyper::{
    Request, Response,
    body::{Body, Incoming},
    server::conn::http1,
    service::service_fn,
};
use rcgen::{CertifiedKey, generate_simple_self_signed};
use rustls::{ServerConfig, pki_types::PrivatePkcs8KeyDer};
use tokio::{
    net::TcpListener,
    task::{JoinHandle, JoinSet},
};
use tokio_rustls::TlsAcceptor;

use super::*;

pub(crate) struct TlsFixture {
    pub(crate) endpoint: Url,
    pub(crate) client: HttpsClient,
    listener: JoinHandle<()>,
}

impl TlsFixture {
    pub(crate) async fn serve<F, Reply, B>(handler: F) -> Self
    where
        F: Fn(Request<Incoming>) -> Reply + Send + Sync + 'static,
        Reply: Future<Output = Response<B>> + Send + 'static,
        B: Body<Data = Bytes> + Send + 'static,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let CertifiedKey { cert, signing_key } =
            generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let cert = cert.der().clone();
        let mut roots = RootCertStore::empty();
        roots.add(cert.clone()).unwrap();
        let client = HttpsClient::new(HttpsClient::client_config(roots).unwrap());
        let server = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert],
                PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
            )
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server));
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let endpoint = Url::parse(&format!(
            "https://localhost:{}",
            listener.local_addr().unwrap().port()
        ))
        .unwrap();
        let handler = Arc::new(handler);
        let listener = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (stream, _) = accepted.unwrap();
                        let acceptor = acceptor.clone();
                        let handler = handler.clone();
                        connections.spawn(async move {
                            let Ok(stream) = acceptor.accept(stream).await else {
                                return;
                            };
                            let service = service_fn(move |req| {
                                let reply = handler(req);
                                async move { Ok::<_, Infallible>(reply.await) }
                            });
                            let _ = http1::Builder::new()
                                .serve_connection(TokioIo::new(stream), service)
                                .await;
                        });
                    }
                    Some(connection) = connections.join_next() => connection.unwrap(),
                }
            }
        });
        Self {
            endpoint,
            client,
            listener,
        }
    }
}

impl Drop for TlsFixture {
    fn drop(&mut self) {
        self.listener.abort();
    }
}

#[tokio::test]
async fn verifies_the_certificate_chain_and_requested_hostname() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let received = Arc::new(AtomicUsize::new(0));
    let server = TlsFixture::serve({
        let received = received.clone();
        move |_| {
            received.fetch_add(1, Ordering::SeqCst);
            async { Response::new(Full::new(Bytes::from_static(b"verified"))) }
        }
    })
    .await;
    let request = || Request::new(Full::new(Bytes::new()));
    let deadline = || Instant::now() + Duration::from_secs(2);
    let read = |reply| bounded_body(reply, 64);
    assert_eq!(
        server
            .client
            .request(&server.endpoint, request(), deadline(), read)
            .await
            .unwrap(),
        b"verified",
    );

    assert!(
        HttpsClient::mozilla()
            .unwrap()
            .request(&server.endpoint, request(), deadline(), read)
            .await
            .is_err()
    );
    let mut wrong_host = server.endpoint.clone();
    wrong_host.set_host(Some("127.0.0.1")).unwrap();
    assert!(
        server
            .client
            .request(&wrong_host, request(), deadline(), read)
            .await
            .is_err()
    );
    assert_eq!(received.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn refuses_plaintext_and_bounds_a_stalled_connection() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let http = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let mut tls = http.clone();
    tls.set_scheme("https").unwrap();

    let mut client = HttpsClient::mozilla().unwrap();
    client.connect_timeout = Duration::from_millis(250);
    let deadline = || Instant::now() + Duration::from_secs(3);
    let request = || {
        let mut request = Request::new(Full::new(Bytes::from_static(b"request-sentinel")));
        let mut authorization = HeaderValue::from_static("auth-header-sentinel");
        authorization.set_sensitive(true);
        request
            .headers_mut()
            .insert(hyper::header::AUTHORIZATION, authorization);
        request
    };
    let read = |reply| bounded_body(reply, 64);
    assert_eq!(
        client
            .request(&http, request(), deadline(), read)
            .await
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput,
    );
    assert_eq!(
        client
            .request(
                &tls,
                request(),
                Instant::now() - Duration::from_secs(1),
                read
            )
            .await
            .unwrap_err()
            .kind(),
        io::ErrorKind::TimedOut,
    );
    assert!(
        time::timeout(Duration::from_millis(25), listener.accept())
            .await
            .is_err()
    );

    let peer = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut bytes = [0u8; 1024];
        let len = stream.read(&mut bytes).await.unwrap();
        assert!(len > 0);
        assert_eq!(bytes[0], 0x16, "expected a TLS handshake record");
        for sentinel in [
            b"request-sentinel".as_slice(),
            b"auth-header-sentinel".as_slice(),
        ] {
            assert!(
                !bytes[..len]
                    .windows(sentinel.len())
                    .any(|slice| slice == sentinel)
            );
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
    };
    let (reply, ()) = tokio::join!(client.request(&tls, request(), deadline(), read), peer,);
    assert!(reply.is_err());

    let stalled = async {
        let (stream, _) = listener.accept().await.unwrap();
        let _stream = stream;
        time::sleep(Duration::from_millis(400)).await;
    };
    let (reply, ()) = tokio::join!(client.request(&tls, request(), deadline(), read), stalled);
    let error = reply.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert_eq!(error.to_string(), "HTTPS connection timed out");
}
