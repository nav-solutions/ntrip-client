//! NTRIP Client implementation

use std::sync::Arc;

use base64::{engine::general_purpose, Engine as _};
use futures::Stream;
use http::{header::USER_AGENT, HeaderMap, HeaderValue, Method};
use rtcm_rs::{rtcm_error::RtcmError, Message, MessageFrame};
use rustls::pki_types::ServerName;
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    select,
    sync::{
        broadcast::Sender as BroadcastSender,
        mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender},
    },
    task::JoinHandle,
};
use tokio_rustls::TlsConnector;
use tracing::{debug, error, trace, warn};

use crate::{
    config::{NtripConfig, NtripCredentials},
    snip::ServerInfo,
    NtripClientError,
};

/// Consecutive corrupted frames (CRC errors, invalid preambles) that close the connection:
/// the stream is not an RTCM stream
const MAX_CONSECUTIVE_ERRORS: usize = 32;

/// Extracts the RTCM frames of a byte stream, whose frames may be split over several reads
/// (TCP segments), or corrupted.
#[derive(Debug, Default)]
struct FrameParser {
    /// Corrupted frames since the last valid frame
    consecutive_errors: usize,
}

impl FrameParser {
    /// Parses all complete frames of `buff`, consumes them, and leaves an incomplete frame
    /// (if any) at the beginning of `buff`, to be completed by the next read.
    fn parse(&mut self, buff: &mut Vec<u8>) -> Vec<(Message, Vec<u8>)> {
        let mut frames = Vec::new();

        loop {
            // synchronization: next preamble
            match buff.iter().position(|b| *b == 0xd3) {
                Some(0) => {},
                Some(i) => {
                    trace!("Skipping {} bytes to the next potential frame", i);
                    buff.drain(..i);
                },
                None => {
                    buff.clear();
                    return frames;
                },
            }

            // header: preamble, length
            if buff.len() < 6 {
                return frames;
            }

            match MessageFrame::new(&buff[..]) {
                Ok(frame) => {
                    let len = frame.frame_len();
                    frames.push((frame.get_message(), buff[..len].to_vec()));
                    buff.drain(..len);
                    self.consecutive_errors = 0;
                },
                Err(RtcmError::Incomplete) => {
                    // frame split over several reads: wait for the next one
                    return frames;
                },
                Err(e) => {
                    // corrupted frame, or 0xd3 within other data: skip this preamble
                    self.consecutive_errors += 1;
                    debug!("RTCM frame error: {} (skipping 1 byte)", e);
                    buff.drain(..1);
                },
            }
        }
    }
}

/// NTRIP Client, used to connect to an NTRIP (RTCM) service.
/// When "mounted", the [NtripHandle] allows real-time messaging
/// through a [Stream] channel.
///
/// ```
/// use tokio::select;
/// use tokio::sync; // broadcast channel
/// use futures::StreamExt; // real-time channel
///
/// use ntrip_client::{
///     NtripClient,
///     NtripConfig,
///     RtcmProvider,
///     NtripCredentials,
///     NtripClientError,
/// };
///
/// async fn basic_listener() -> Result<(), anyhow::Error> {
///
///     // this network does not require SSL
///     let config = NtripConfig::from_provider(RtcmProvider::Centipede);
///
///     // adapt your credentials to the network
///     let creds = NtripCredentials::default()
///         .with_username("centipede")
///         .with_password("password");
///
///     // client definition
///     let mut client = NtripClient::new(config, creds)
///         .await?;
///
///     // list available mountpoints
///     let mountpoints = client.list_mounts()
///         .await?;
///
///     for remote in mountpoints.services {
///         println!("{} - {}", remote.name, remote.details);
///     }
///
///     // subscribe to remote server
///     let mut handle = client.mount("VALDM").await?;
///
///     // listening
///     loop {
///         select! {
///             message = handle.next() => match message {
///                 Some(msg) => {
///                     println!("received RTCM message: {:?}", msg);
///                 },
///                 None => {
///                     println!("End of stream!");
///                     break;
///                 },
///             },
///         }
///     }
///
///     Ok(())
/// }
///
/// basic_listener();
/// ```
pub struct NtripClient {
    config: NtripConfig,
    creds: NtripCredentials,
}

/// [NtripHandle] is the Mount handle, it implements [Stream]
/// which is how you can receive messages in real-time.
pub struct NtripHandle<RX = UnboundedReceiver<(Message, Vec<u8>)>> {
    _rx_handle: tokio::task::JoinHandle<()>,
    ntrip_rx: RX,
    exit_tx: BroadcastSender<()>,
}

impl NtripClient {
    pub async fn new(
        config: NtripConfig,
        creds: NtripCredentials,
    ) -> Result<Self, NtripClientError> {
        Ok(NtripClient { config, creds })
    }

    /// List available mounts on the NTRIP server
    pub async fn list_mounts(&mut self) -> Result<ServerInfo, NtripClientError> {
        let client = reqwest::Client::builder()
            .http1_ignore_invalid_headers_in_responses(true)
            .http09_responses()
            .user_agent(format!(
                "NTRIP {}/{}",
                env!("CARGO_PKG_NAME"),
                env!("CARGO_PKG_VERSION")
            ))
            .build()?;

        // TODO: auth etc.
        let proto = if self.config.use_tls { "https" } else { "http" };

        let req = client
            .request(
                Method::GET,
                format!("{}://{}:{}", proto, self.config.host, self.config.port),
            )
            .header("Ntrip-Version", "NTRIP/2.0")
            .build()?;

        let res = client.execute(req).await?;

        trace!("Fetched NTRIP response: {:?}", res.status());

        let body = res.text().await?;

        let lines = body.lines().collect::<Vec<&str>>();

        let snip_info = ServerInfo::parse(lines.iter().cloned());

        Ok(snip_info)
    }

    /// 'Mount' the [NtripClient] from remote $url/$mount service point.
    /// On success, you can then start listening to messages from the server.
    ///
    /// ## Input
    /// - mount: readable remote mount point (server name)
    /// - exit_tx: [BroadcastSender] is passed to allow graceful exit on errors
    ///
    /// ## Output
    /// - [NtripHandle] which implements [Stream] to receive messages in real-time.
    pub async fn mount(
        &mut self,
        mount: impl ToString,
    ) -> Result<NtripHandle<UnboundedReceiver<(Message, Vec<u8>)>>, NtripClientError> {
        let (ntrip_tx, ntrip_rx) = unbounded_channel();

        let (_rx_handle, exit_tx) = self.mount_internal(mount, ntrip_tx).await?;

        Ok(NtripHandle {
            _rx_handle: _rx_handle,
            ntrip_rx: ntrip_rx,
            exit_tx: exit_tx,
        })
    }

    /// 'Mount' the [NtripClient] from remote $url/$mount service point.
    /// On success, you can then start listening to messages from the server.
    ///
    /// ## Input
    /// - mount: readable remote mount point (server name)
    /// - exit_tx: [BroadcastSender] is passed to allow graceful exit on errors
    ///
    /// ## Output
    /// - [NtripHandle<()>] which will route received messages throught the provided channel
    pub async fn mount_with_sink(
        &mut self,
        mount: impl ToString,
        ntrip_tx: UnboundedSender<(Message, Vec<u8>)>,
    ) -> Result<NtripHandle<()>, NtripClientError> {
        let (_rx_handle, exit_tx) = self.mount_internal(mount, ntrip_tx).await?;

        Ok(NtripHandle {
            _rx_handle: _rx_handle,
            ntrip_rx: (),
            exit_tx: exit_tx,
        })
    }

    /// 'Mount' the [NtripClient] from remote $url/$mount service point.
    /// On success, you can then start listening to messages from the server.
    ///
    /// ## Input
    /// - mount: readable remote mount point (server name)
    /// - exit_tx: [BroadcastSender] is passed to allow graceful exit on errors
    ///
    /// ## Output
    /// - [NtripHandle] which will route received messages throught the provided channel
    async fn mount_internal(
        &mut self,
        mount: impl ToString,
        ntrip_tx: UnboundedSender<(Message, Vec<u8>)>,
    ) -> Result<(JoinHandle<()>, BroadcastSender<()>), NtripClientError> {
        debug!(
            "Connecting to NTRIP server {}/{}",
            self.config.to_url(),
            mount.to_string()
        );

        let (exit_tx, _exit_rx) = tokio::sync::broadcast::channel(1);

        let sock = TcpStream::connect(&self.config.to_url()).await?;

        let rx_handle = match self.config.use_tls {
            true => {
                debug!("Using TLS connection");

                let mut root_cert_store = rustls::RootCertStore::empty();
                root_cert_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

                let tls_config = rustls::ClientConfig::builder()
                    .with_root_certificates(root_cert_store)
                    .with_no_client_auth();
                let connector = TlsConnector::from(Arc::new(tls_config));
                let dnsname = ServerName::try_from(self.config.host.clone())?;

                let tls_sock = connector.connect(dnsname, sock).await?;

                Self::handle_connection(
                    &self.config,
                    &self.creds,
                    &mount.to_string(),
                    ntrip_tx,
                    exit_tx.clone(),
                    tls_sock,
                )
                .await?
            },
            false => {
                debug!("Using plain TCP connection");

                Self::handle_connection(
                    &self.config,
                    &self.creds,
                    &mount.to_string(),
                    ntrip_tx,
                    exit_tx.clone(),
                    sock,
                )
                .await?
            },
        };

        Ok((rx_handle, exit_tx))
    }

    pub async fn handle_connection(
        config: &NtripConfig,
        creds: &NtripCredentials,
        mount: &str,
        ntrip_tx: UnboundedSender<(Message, Vec<u8>)>,
        exit_tx: BroadcastSender<()>,
        mut sock: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    ) -> Result<JoinHandle<()>, NtripClientError> {
        // Setup HTTP headers
        let mut headers = HeaderMap::new();
        headers.append(
            USER_AGENT,
            HeaderValue::from_str(&format!(
                "NTRIP {}/{}",
                env!("CARGO_PKG_NAME"),
                env!("CARGO_PKG_VERSION")
            ))?,
        );

        headers.append("Ntrip-Version", HeaderValue::from_static("NTRIP/2.0"));
        headers.append("Accept", HeaderValue::from_static("*/*"));
        headers.append("Connection", HeaderValue::from_static("close"));

        // If we have credentials, add the Authorization header
        if !creds.user.is_empty() {
            let auth = general_purpose::STANDARD.encode(format!("{}:{}", creds.user, creds.pass));
            headers.append(
                "Authorization",
                HeaderValue::from_str(&format!("Basic {}", auth))?,
            );
        }

        trace!("Headers: {:#?}", headers);

        // Write HTTP request
        trace!("Write HTTP request");
        sock.write_all(format!("GET /{} HTTP/1.0\r\n", mount).as_bytes())
            .await?;
        sock.write_all(format!("Host: {}\r\n", config.to_url()).as_bytes())
            .await?;

        // Write HTTP headers
        trace!("Writing headers");
        for h in headers.iter() {
            sock.write_all(format!("{}: {}\r\n", h.0.as_str(), h.1.to_str()?).as_bytes())
                .await?;
        }

        sock.write_all(b"\r\n").await?;
        sock.flush().await?;

        trace!("Reading response");
        let mut buff = Vec::with_capacity(1024);

        // Perform a first read to get the response status
        let n = sock.read_buf(&mut buff).await?;
        trace!("Read {} bytes, current buffer {} bytes", n, buff.len());

        // Parse out response status
        let r = String::from_utf8_lossy(&buff[..n]);
        match r.lines().next() {
            Some(status) if status.starts_with("SOURCETABLE") => {
                // NTRIP casters answer an unknown (or offline) mount point with their source table
                error!(
                    "NTRIP server returned its source table: unknown mount point {}",
                    mount
                );
                return Err(NtripClientError::ResponseError(format!(
                    "unknown mount point \"{}\" (source table returned)",
                    mount
                )));
            },
            Some(status) if status.contains("200 OK") => {
                trace!("Got 200 OK response");
            },
            Some(status) => {
                error!("NTRIP server returned error: {}", status);
                return Err(NtripClientError::ResponseError(status.to_string()));
            },
            None => {
                error!("NTRIP server returned empty response");
                return Err(NtripClientError::ResponseError("empty response".into()));
            },
        }

        // Flush buffer until the first RTCM message (0xd3)
        if let Some(i) = buff.iter().enumerate().find(|(_i, b)| **b == 0xd3) {
            trace!(
                "Trimming buffer to next potential frame start at index {}",
                i.0
            );
            let _ = buff.drain(..i.0);
        }

        // Spawn a task to handle incoming NTRIP data

        let mut exit_rx = exit_tx.subscribe();
        let rx_handle = tokio::task::spawn(async move {
            // Frames split over several reads, corrupted frames
            let mut parser = FrameParser::default();

            'listener: loop {
                select! {
                    n = sock.read_buf(&mut buff) => match n {
                        Ok(n) => {
                            trace!("Read {} bytes, current buffer {} bytes", n, buff.len());
                            trace!("Appended {:02x?}", &buff[buff.len()-n..][..n]);

                            // Parse out the complete RTCM frames (including the data received
                            // with the response of the caster)
                            for (message, raw_data) in parser.parse(&mut buff) {
                                trace!("Parsed RTCM message: {:?} ({} bytes)", message, raw_data.len());
                                if ntrip_tx.send((message, raw_data)).is_err() {
                                    debug!("NTRIP handle dropped");
                                    break 'listener;
                                }
                            }

                            // Handle zero length read (connection closed)
                            if n == 0 {
                                warn!("Zero length response");
                                break 'listener;
                            }

                            // If we keep getting corrupted frames, this is not an RTCM stream
                            if parser.consecutive_errors >= MAX_CONSECUTIVE_ERRORS {
                                error!("Too many corrupted frames, closing connection");
                                break 'listener;
                            }
                        },
                        Err(e) => {
                            error!("socket read error: {}", e);
                            break;
                        },
                    },
                    _ = exit_rx.recv() => {
                        error!("Exiting NTRIP read loop on signal");
                        break;
                    }
                }
            }

            warn!("NTRIP read loop exiting");

            if !buff.is_empty() {
                warn!("Dropping {} bytes of unparsed data", buff.len());

                if let Ok(s) = String::from_utf8(buff) {
                    debug!("Unparsed data:\r\n{}", s);
                }
            }
        });

        Ok(rx_handle)
    }
}

impl<RX> NtripHandle<RX> {
    /// Check whether the NTRIP connection is still active (i.e. the read task is still running)
    pub fn is_running(&self) -> bool {
        !self._rx_handle.is_finished()
    }
}

/// [Stream] NTRIP [Message]'s from an [NtripHandle]
impl Stream for NtripHandle<UnboundedReceiver<(Message, Vec<u8>)>> {
    type Item = (Message, Vec<u8>);

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.ntrip_rx.poll_recv(cx)
    }
}

impl<RX> Drop for NtripHandle<RX> {
    fn drop(&mut self) {
        let _ = self.exit_tx.send(());
    }
}

#[cfg(test)]
mod parser {
    use super::*;
    use rtcm_rs::{msg::Msg1005T, MessageBuilder};

    fn frame(id: u16) -> Vec<u8> {
        let message = Message::Msg1005(Msg1005T {
            reference_station_id: id,
            antenna_ref_point_ecef_x_m: 4_201_000.0,
            antenna_ref_point_ecef_y_m: 177_000.0,
            antenna_ref_point_ecef_z_m: 4_779_000.0,
            ..Default::default()
        });
        MessageBuilder::new()
            .build_message(&message)
            .unwrap()
            .to_vec()
    }

    fn ids(frames: &[(Message, Vec<u8>)]) -> Vec<u16> {
        frames
            .iter()
            .map(|(m, _)| match m {
                Message::Msg1005(m) => m.reference_station_id,
                _ => panic!("unexpected message"),
            })
            .collect()
    }

    /// Frames split over many reads (TCP segments): nothing is lost, no error
    #[test]
    fn split_frames() {
        let stream = (1..=10).flat_map(frame).collect::<Vec<_>>();

        for chunk in [1, 2, 3, 7, 19, 64, 1000] {
            let mut parser = FrameParser::default();
            let (mut buff, mut frames) = (Vec::new(), Vec::new());

            for bytes in stream.chunks(chunk) {
                buff.extend_from_slice(bytes);
                frames.extend(parser.parse(&mut buff));
                assert_eq!(parser.consecutive_errors, 0, "chunks of {} bytes", chunk);
            }

            assert_eq!(
                ids(&frames),
                (1..=10).collect::<Vec<_>>(),
                "chunks of {} bytes",
                chunk
            );
            assert!(buff.is_empty());
        }
    }

    /// Corrupted frames and other data are skipped, the stream resynchronizes
    #[test]
    fn corrupted_frames() {
        let mut corrupted = frame(2);
        let len = corrupted.len();
        corrupted[len - 1] ^= 0xff; // CRC

        let mut stream = b"ICY 200 OK\r\n\r\n".to_vec();
        stream.extend(frame(1));
        stream.extend(corrupted);
        stream.extend([0xd3, 0x00, 0x13, 0x42]); // false preamble
        stream.extend(b"$GPGGA,garbage*00\r\n");
        stream.extend(frame(3));

        let mut parser = FrameParser::default();
        let mut buff = stream;
        let frames = parser.parse(&mut buff);

        assert_eq!(ids(&frames), [1, 3]);
        assert_eq!(
            parser.consecutive_errors, 0,
            "reset by the last valid frame"
        );
        assert!(buff.is_empty());
    }
}

#[cfg(test)]
mod caster {
    use super::*;
    use futures::StreamExt;
    use rtcm_rs::{msg::Msg1005T, MessageBuilder};
    use tokio::net::TcpListener;

    /// Local caster: answers `response`, then streams `data` one byte at a time
    async fn caster(response: &'static [u8], data: Vec<u8>) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0u8; 1024];
            let _ = socket.read(&mut request).await;
            socket.write_all(response).await.unwrap();
            for byte in data {
                if socket.write_all(&[byte]).await.is_err() {
                    return;
                }
                socket.flush().await.unwrap();
            }
        });
        port
    }

    fn config(port: u16) -> NtripConfig {
        NtripConfig {
            host: "127.0.0.1".to_string(),
            port,
            use_tls: false,
        }
    }

    /// Frames received one byte at a time: the connection remains open, nothing is lost
    #[tokio::test]
    async fn byte_per_byte() {
        let mut data = Vec::new();
        for id in 1..=5 {
            let message = Message::Msg1005(Msg1005T {
                reference_station_id: id,
                ..Default::default()
            });
            data.extend(MessageBuilder::new().build_message(&message).unwrap());
        }

        let port = caster(b"ICY 200 OK\r\n\r\n", data).await;
        let mut client = NtripClient::new(config(port), NtripCredentials::default())
            .await
            .unwrap();
        let handle = client.mount("MOUNT").await.unwrap();

        let ids = handle
            .map(|(m, _)| match m {
                Message::Msg1005(m) => m.reference_station_id,
                _ => 0,
            })
            .collect::<Vec<_>>()
            .await;

        assert_eq!(ids, [1, 2, 3, 4, 5]);
    }

    /// Unknown mount point: the caster returns its source table
    #[tokio::test]
    async fn source_table() {
        let port = caster(
            b"SOURCETABLE 200 OK\r\nContent-Type: text/plain\r\n\r\nSTR;CT;CT;RTCM 3.3;\r\nENDSOURCETABLE\r\n",
            vec![],
        )
        .await;
        let mut client = NtripClient::new(config(port), NtripCredentials::default())
            .await
            .unwrap();
        let error = client.mount("UNKNOWN").await.err().unwrap();
        assert!(
            matches!(error, NtripClientError::ResponseError(ref s) if s.contains("unknown mount point"))
        );
    }
}

#[cfg(test)]
mod tests {
    use std::env;

    use futures::StreamExt;
    use rustls::crypto::CryptoProvider;
    use tracing::debug;

    use super::*;
    use crate::config::NtripCredentials;

    fn setup_logging() {
        let _ = tracing_subscriber::FmtSubscriber::builder()
            .compact()
            .without_time()
            .with_max_level(tracing::level_filters::LevelFilter::DEBUG)
            .try_init();
    }

    #[tokio::test]
    #[ignore = "Requires NTRIP config from the environment"]
    async fn test_ntrip_client() {
        setup_logging();

        // Install the default crypto provider
        CryptoProvider::install_default(rustls::crypto::ring::default_provider()).ok();

        debug!("Connecting to NTRIP server");

        let (exit_tx, _exit_rx) = tokio::sync::broadcast::channel(1);

        let mount = env::var("NTRIP_MOUNT").unwrap_or("ARGOACU".to_string());
        let config = env::var("NTRIP_HOST")
            .unwrap_or("rtk2go".to_string())
            .parse::<NtripConfig>()
            .unwrap();
        let creds = NtripCredentials {
            user: env::var("NTRIP_USER").unwrap_or("user".into()),
            pass: env::var("NTRIP_PASS").unwrap_or("pass".into()),
        };

        let mut client = NtripClient::new(config, creds).await.unwrap();

        let mut h = client.mount(mount.to_string()).await.unwrap();

        for _i in 0..10 {
            let (m, d) = h.next().await.unwrap();
            debug!("Got RTCM message: {:?}", m);
            debug!("Raw data: {:02x?}", d);
        }

        let _ = exit_tx.send(());
    }
}
