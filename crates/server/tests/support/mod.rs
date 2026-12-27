// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::future::poll_fn;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;

use axum::http::{Request, Response, StatusCode, Version};
use bytes::{Buf, Bytes, BytesMut};
use h3::client::{RequestStream, SendRequest};
use quinn::crypto::rustls::QuicClientConfig;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use tokio::net::TcpStream;
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

pub const SERVER_NAME: &str = "localhost";
pub const ALPN_HTTP_1_1: &[u8] = b"http/1.1";
pub const ALPN_HTTP_2: &[u8] = b"h2";
const ALPN_HTTP_3: &[u8] = b"h3";

pub type Http3Stream = RequestStream<h3_quinn::BidiStream<Bytes>, Bytes>;

pub struct TrustingClient {
    roots: Arc<RootCertStore>,
}

impl TrustingClient {
    pub fn for_data_dir(data_dir: &Path) -> Result<Self, Box<dyn Error>> {
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from_pem_file(
            data_dir.join("tls").join("cert.pem"),
        )?)?;
        Ok(Self {
            roots: Arc::new(roots),
        })
    }

    fn tls_config(&self, alpn_protocols: &[&[u8]]) -> Result<ClientConfig, Box<dyn Error>> {
        let mut config =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()?
                .with_root_certificates(Arc::clone(&self.roots))
                .with_no_client_auth();
        config.alpn_protocols = alpn_protocols
            .iter()
            .map(|protocol| protocol.to_vec())
            .collect();
        Ok(config)
    }

    pub async fn connect_tls(
        &self,
        address: SocketAddr,
        alpn_protocols: &[&[u8]],
    ) -> Result<TlsStream<TcpStream>, Box<dyn Error>> {
        let connector = TlsConnector::from(Arc::new(self.tls_config(alpn_protocols)?));
        Ok(connector
            .connect(
                ServerName::try_from(SERVER_NAME)?,
                TcpStream::connect(address).await?,
            )
            .await?)
    }

    pub async fn connect_quic(
        &self,
        address: SocketAddr,
    ) -> Result<quinn::Connection, Box<dyn Error>> {
        let crypto = QuicClientConfig::try_from(self.tls_config(&[ALPN_HTTP_3])?)?;
        let endpoint = quinn::Endpoint::client(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))?;
        Ok(endpoint
            .connect_with(
                quinn::ClientConfig::new(Arc::new(crypto)),
                address,
                SERVER_NAME,
            )?
            .await?)
    }

    pub async fn connect_http3(&self, address: SocketAddr) -> Result<Http3Client, Box<dyn Error>> {
        let connection = self.connect_quic(address).await?;
        let (mut driver, sender) =
            h3::client::new(h3_quinn::Connection::new(connection.clone())).await?;
        let driver = tokio::spawn(async move {
            let ended = poll_fn(|cx| driver.poll_close(cx)).await;
            eprintln!("HTTP/3 client connection ended: {ended}");
        });
        Ok(Http3Client {
            connection,
            sender,
            driver,
        })
    }
}

pub struct Http3Client {
    pub connection: quinn::Connection,
    sender: SendRequest<h3_quinn::OpenStreams, Bytes>,
    driver: JoinHandle<()>,
}

impl Http3Client {
    pub async fn send(&mut self, request: Request<()>) -> Result<Http3Stream, Box<dyn Error>> {
        Ok(self.sender.send_request(request).await?)
    }

    pub async fn get(&mut self, path: &str) -> Result<(Response<()>, Bytes), Box<dyn Error>> {
        let request = Request::get(format!("https://{SERVER_NAME}{path}")).body(())?;
        let mut stream = self.send(request).await?;
        stream.finish().await?;
        let response = stream.recv_response().await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.version(), Version::HTTP_3);
        let mut body = BytesMut::new();
        while let Some(mut chunk) = stream.recv_data().await? {
            body.extend_from_slice(&chunk.copy_to_bytes(chunk.remaining()));
        }
        Ok((response, body.freeze()))
    }

    pub async fn closed_by_server(self) -> Result<quinn::ConnectionError, Box<dyn Error>> {
        let reason = self.connection.closed().await;
        self.driver.await?;
        Ok(reason)
    }
}
