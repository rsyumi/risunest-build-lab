//! TLS for native HTTP and WebSocket connections. Servers are verified with
//! the platform's own trust decision, so a CA the user installed counts
//! wherever the platform honors it: native-tls on Windows, macOS, Linux and
//! iOS, and the Android certificate verifier on Android, which follows the
//! app's network security config (system and user CAs).
//!
//! On Linux and Android a builder gets a finished TLS value, so the TLS
//! options of the builder, such as added roots, have no effect.

/// An async client builder whose servers are verified by the platform.
pub(crate) fn client_builder() -> reqwest::ClientBuilder {
    apply(reqwest::Client::builder())
}

/// Applies platform verification to a builder another component created.
pub(crate) fn apply(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    #[cfg(test)]
    let builder = builder.dns_resolver(loopback::resolver());
    #[cfg(not(any(target_os = "android", target_os = "linux")))]
    {
        builder.use_native_tls()
    }
    #[cfg(target_os = "linux")]
    {
        match linux::connector() {
            Some(connector) => builder.use_preconfigured_tls(connector),
            // `build` tries again and returns the error.
            None => builder.use_native_tls(),
        }
    }
    #[cfg(target_os = "android")]
    {
        match android::http_config() {
            Some(config) => builder.use_preconfigured_tls(config),
            None => builder.use_preconfigured_tls(android::VerifierUnavailable),
        }
    }
}

/// A blocking client builder whose servers are verified by the platform.
pub(crate) fn blocking_client_builder() -> reqwest::blocking::ClientBuilder {
    let builder = reqwest::blocking::Client::builder();
    #[cfg(test)]
    let builder = builder.dns_resolver(loopback::resolver());
    #[cfg(not(any(target_os = "android", target_os = "linux")))]
    {
        builder.use_native_tls()
    }
    #[cfg(target_os = "linux")]
    {
        match linux::connector() {
            Some(connector) => builder.use_preconfigured_tls(connector),
            // `build` tries again and returns the error.
            None => builder.use_native_tls(),
        }
    }
    #[cfg(target_os = "android")]
    {
        match android::http_config() {
            Some(config) => builder.use_preconfigured_tls(config),
            None => builder.use_preconfigured_tls(android::VerifierUnavailable),
        }
    }
}

/// The connector for `wss` connections, or `None` when TLS is unavailable.
pub(crate) fn websocket_connector() -> Option<tokio_tungstenite::Connector> {
    #[cfg(not(any(target_os = "android", target_os = "linux")))]
    {
        native_tls::TlsConnector::new()
            .ok()
            .map(tokio_tungstenite::Connector::NativeTls)
    }
    #[cfg(target_os = "linux")]
    {
        linux::connector().map(tokio_tungstenite::Connector::NativeTls)
    }
    #[cfg(target_os = "android")]
    {
        android::websocket_config()
            .map(|config| tokio_tungstenite::Connector::Rustls(std::sync::Arc::new(config)))
    }
}

/// Keeps the requests of a test on this machine.
#[cfg(test)]
pub(crate) mod loopback {
    use reqwest::dns::{Addrs, Name, Resolve, Resolving};
    use std::{
        io::Write,
        net::{Ipv4Addr, SocketAddr},
        sync::{Arc, Once},
    };

    /// `localhost` and the names that are reserved for it or for nobody.
    fn is_local_name(name: &str) -> bool {
        !name.contains('.')
            || [".localhost", ".test", ".invalid", ".example"]
                .iter()
                .any(|end| name.ends_with(end))
    }

    pub(crate) fn assert_local(url: &url::Url) {
        let local = match url.host() {
            Some(url::Host::Ipv4(address)) => address.is_loopback(),
            Some(url::Host::Ipv6(address)) => address.is_loopback(),
            Some(url::Host::Domain(name)) => is_local_name(name),
            None => true,
        };
        if !local {
            refuse(url.host_str().unwrap_or_default());
        }
    }

    extern "C" {
        fn atexit(callback: extern "C" fn()) -> std::ffi::c_int;
        fn _exit(code: std::ffi::c_int) -> !;
    }

    extern "C" fn fail_the_run() {
        unsafe { _exit(101) }
    }

    /// A caller can take the panic for a failed request and its test can still pass, so the run fails at its end too.
    fn refuse(host: &str) -> ! {
        static FAIL_THE_RUN: Once = Once::new();
        FAIL_THE_RUN.call_once(|| assert_eq!(unsafe { atexit(fail_the_run) }, 0));
        let message = format!("a test may only reach a loopback server: {host}");
        let thread = std::thread::current();
        // The harness does not capture this handle, so the line also shows for a test that passes.
        let _ = writeln!(std::io::stderr(), "{message} ({})", thread.name().unwrap_or("unnamed"));
        panic!("{message}");
    }

    struct Loopback;

    impl Resolve for Loopback {
        fn resolve(&self, name: Name) -> Resolving {
            let host = name.as_str();
            let answer: Result<Addrs, Box<dyn std::error::Error + Send + Sync>> =
                if host == "localhost" || host.ends_with(".localhost") {
                    Ok(Box::new(std::iter::once(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))))
                } else if is_local_name(host) {
                    Err(format!("a test may only reach a loopback server: {host}").into())
                } else {
                    refuse(host)
                };
            Box::pin(std::future::ready(answer))
        }
    }

    /// Answers `localhost` only. A name that a test maps with `resolve` does not get here.
    pub(crate) fn resolver() -> Arc<impl Resolve> {
        Arc::new(Loopback)
    }
}

/// OpenSSL reads the whole CA bundle for each new connector, which takes tens
/// of milliseconds, so the connections of a while share one. It holds only what
/// `TlsConnector::new` sets: each client keeps its own proxy, redirect rule,
/// timeouts and connections, and OpenSSL resumes no session unless it is told to.
#[cfg(target_os = "linux")]
mod linux {
    use native_tls::TlsConnector;
    use std::{
        env,
        os::unix::fs::MetadataExt,
        path::{Path, PathBuf},
        sync::{Mutex, PoisonError},
        time::{Duration, Instant},
    };

    /// Where distributions keep the CA bundle and the single certificates.
    const PLACES: [&str; 9] = [
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
        "/etc/pki/tls/certs/ca-bundle.crt",
        "/etc/ssl/ca-bundle.pem",
        "/etc/pki/tls/cacert.pem",
        "/etc/pki/tls/cert.pem",
        "/etc/ssl/cert.pem",
        "/etc/ssl/certs",
        "/etc/pki/tls/certs",
    ];

    /// A change outside [`PLACES`] counts after this time.
    pub(super) const LIFETIME: Duration = Duration::from_secs(600);

    /// Device, inode, size and time of the last change of each place.
    type State = Vec<Option<(u64, u64, u64, i64, i64)>>;

    fn state(places: &[PathBuf]) -> State {
        let read = |path: &PathBuf| {
            let data = std::fs::metadata(path).ok()?;
            Some((
                data.dev(),
                data.ino(),
                data.size(),
                data.ctime(),
                data.ctime_nsec(),
            ))
        };
        places.iter().map(read).collect()
    }

    struct Kept {
        connector: TlsConnector,
        state: State,
        built: Instant,
    }

    pub(super) struct Slot(Mutex<Option<Kept>>);

    impl Slot {
        pub(super) const fn new() -> Self {
            Self(Mutex::new(None))
        }

        /// The kept connector, or a new one once it is too old or a place changed.
        /// Requests that start together wait for one connector.
        pub(super) fn get(
            &self,
            places: &[PathBuf],
            now: Instant,
            build: impl FnOnce() -> native_tls::Result<TlsConnector>,
        ) -> Option<TlsConnector> {
            let mut slot = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            // Read before the bundle, so that a change beside the build shows next time.
            let state = state(places);
            if let Some(kept) = slot.as_ref() {
                if kept.state == state && now.saturating_duration_since(kept.built) < LIFETIME {
                    return Some(kept.connector.clone());
                }
            }
            *slot = None;
            let connector = build().ok()?;
            *slot = Some(Kept {
                connector: connector.clone(),
                state,
                built: now,
            });
            Some(connector)
        }
    }

    pub(super) fn connector() -> Option<TlsConnector> {
        static SLOT: Slot = Slot::new();
        let file = env::var_os("SSL_CERT_FILE").map(PathBuf::from);
        let directories = env::var_os("SSL_CERT_DIR").unwrap_or_default();
        let places: Vec<PathBuf> = PLACES
            .iter()
            .map(|place| Path::new(place).to_owned())
            .chain(file)
            .chain(env::split_paths(&directories))
            .collect();
        SLOT.get(&places, Instant::now(), TlsConnector::new)
    }
}

#[cfg(target_os = "android")]
mod android {
    use rustls_platform_verifier::BuilderVerifierExt;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    static VERIFIER_READY: AtomicBool = AtomicBool::new(false);

    /// A TLS value reqwest does not recognize, so `build` fails instead of a
    /// handshake reaching a verifier that has no JVM to call.
    pub(super) struct VerifierUnavailable;

    #[no_mangle]
    pub extern "system" fn Java_io_github_rsyumi_risunest_PlatformTls_initialize<'local>(
        mut env: jni022::EnvUnowned<'local>,
        _class: jni022::objects::JClass<'local>,
        context: jni022::objects::JObject<'local>,
    ) {
        env.with_env(|env| -> jni022::errors::Result<()> {
            match rustls_platform_verifier::android::init_with_env(env, context) {
                Ok(()) => VERIFIER_READY.store(true, Ordering::Release),
                Err(_) => env.exception_clear(),
            }
            Ok(())
        })
        .resolve::<jni022::errors::LogErrorAndDefault>();
    }

    fn config(alpn_protocols: Vec<Vec<u8>>) -> Option<rustls::ClientConfig> {
        if !VERIFIER_READY.load(Ordering::Acquire) {
            return None;
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut config = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(rustls::ALL_VERSIONS)
            .ok()?
            .with_platform_verifier()
            .ok()?
            .with_no_client_auth();
        config.alpn_protocols = alpn_protocols;
        Some(config)
    }

    /// Offers the protocols reqwest offers with its own rustls configuration.
    pub(super) fn http_config() -> Option<rustls::ClientConfig> {
        config(vec![b"h2".to_vec(), b"http/1.1".to_vec()])
    }

    /// WebSocket upgrades need HTTP/1.1, so no protocol is offered.
    pub(super) fn websocket_config() -> Option<rustls::ClientConfig> {
        config(Vec::new())
    }
}

#[cfg(all(test, not(target_os = "android")))]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::{
            atomic::{AtomicU32, Ordering},
            Arc,
        },
        thread::JoinHandle,
        time::Duration,
    };
    #[cfg(target_os = "linux")]
    use std::time::Instant;

    /// A `localhost` endpoint with a self-signed certificate no platform
    /// store holds. It answers `connections` TLS connections; a handshake the
    /// client refuses ends that connection.
    struct Endpoint {
        port: u16,
        /// DER
        certificate: Vec<u8>,
        server: JoinHandle<()>,
    }

    fn endpoint(connections: usize) -> Endpoint {
        // OpenSSL looks an issuer up by name, so no two certificates share one.
        static ISSUED: AtomicU32 = AtomicU32::new(0);
        let mut params = rcgen::CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
        params.distinguished_name.push(
            rcgen::DnType::CommonName,
            format!(
                "risunest platform tls endpoint {}",
                ISSUED.fetch_add(1, Ordering::Relaxed)
            ),
        );
        let signing_key = rcgen::KeyPair::generate().unwrap();
        let cert = params.self_signed(&signing_key).unwrap();
        let certificate = cert.der().to_vec();
        let config = Arc::new(
            rustls::ServerConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                rustls::pki_types::PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
            )
            .unwrap(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            for _ in 0..connections {
                let (socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut stream = rustls::StreamOwned::new(
                    rustls::ServerConnection::new(config.clone()).unwrap(),
                    socket,
                );
                let mut head = Vec::new();
                let mut byte = [0];
                while !head.ends_with(b"\r\n\r\n") {
                    if stream.read_exact(&mut byte).is_err() {
                        break;
                    }
                    head.push(byte[0]);
                }
                if head.ends_with(b"\r\n\r\n") {
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    );
                    let _ = stream.flush();
                }
            }
        });
        Endpoint {
            port,
            certificate,
            server,
        }
    }

    fn platform_store_refused(error: &(dyn std::error::Error + 'static)) -> bool {
        let mut source = Some(error);
        while let Some(error) = source {
            if error.is::<native_tls::Error>() {
                return true;
            }
            source = error.source();
        }
        false
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn async_clients_and_the_http_plugin_verify_with_the_platform_store() {
        let endpoint = endpoint(2);
        let url = format!("https://localhost:{}/", endpoint.port);
        let runtime = runtime();
        for builder in [client_builder(), apply(reqwest::ClientBuilder::new())] {
            let client = builder.no_proxy().build().unwrap();
            let error = runtime.block_on(client.get(&url).send()).unwrap_err();
            assert!(error.is_connect(), "{error:?}");
            assert!(platform_store_refused(&error), "{error:?}");
        }
        endpoint.server.join().unwrap();
    }

    #[test]
    fn blocking_clients_verify_with_the_platform_store() {
        let endpoint = endpoint(1);
        let client = blocking_client_builder().no_proxy().build().unwrap();
        let error = client
            .get(format!("https://localhost:{}/", endpoint.port))
            .send()
            .unwrap_err();
        assert!(platform_store_refused(&error), "{error:?}");
        endpoint.server.join().unwrap();
    }

    #[test]
    fn a_test_reaches_only_this_machine() {
        const REFUSED: &str = "RISUNEST_TEST_REFUSED_HOST";
        let runtime = runtime();
        let client = client_builder().no_proxy().build().unwrap();
        if std::env::var_os(REFUSED).is_some() {
            let sent = std::panic::AssertUnwindSafe(|| {
                runtime.block_on(client.get("http://outside.example.com/").send())
            });
            assert!(std::panic::catch_unwind(sent).is_err());
            return;
        }
        let error = runtime
            .block_on(client.get("http://storage.invalid/").send())
            .unwrap_err();
        assert!(format!("{error:?}").contains("a loopback server: storage.invalid"), "{error:?}");
        // The caller above swallows the refusal, and its run still fails.
        let run = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "platform_tls::tests::a_test_reaches_only_this_machine"])
            .env(REFUSED, "1")
            .output()
            .unwrap();
        let (passed, refused) = (String::from_utf8_lossy(&run.stdout), String::from_utf8_lossy(&run.stderr));
        assert!(passed.contains("1 passed"), "{passed}{refused}");
        assert!(refused.contains("a loopback server: outside.example.com"), "{refused}");
        assert_eq!(run.status.code(), Some(101));
    }

    #[test]
    fn a_trusted_certificate_still_has_to_name_the_host() {
        let endpoint = endpoint(2);
        let client = client_builder()
            .no_proxy()
            // An added root counts only without a finished TLS value.
            .use_native_tls()
            .add_root_certificate(reqwest::Certificate::from_der(&endpoint.certificate).unwrap())
            .build()
            .unwrap();
        let runtime = runtime();
        let response = runtime
            .block_on(client.get(format!("https://localhost:{}/", endpoint.port)).send())
            .unwrap();
        assert_eq!(runtime.block_on(response.text()).unwrap(), "ok");
        let error = runtime
            .block_on(client.get(format!("https://127.0.0.1:{}/", endpoint.port)).send())
            .unwrap_err();
        assert!(platform_store_refused(&error), "{error:?}");
        endpoint.server.join().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_connector_is_kept_until_it_is_old_or_a_place_changes() {
        let directory = tempfile::tempdir().unwrap();
        let [bundle, missing, next] =
            ["bundle.pem", "missing.pem", "next.pem"].map(|name| directory.path().join(name));
        std::fs::write(&bundle, "one").unwrap();
        let places = [bundle.clone(), missing.clone()];
        let slot = linux::Slot::new();
        let start = Instant::now();
        let mut built = 0;
        let mut builds = |now| {
            slot.get(&places, now, || {
                built += 1;
                native_tls::TlsConnector::new()
            })
            .unwrap();
            built
        };
        assert_eq!(builds(start), 1);
        assert_eq!(builds(start + linux::LIFETIME - Duration::from_secs(1)), 1);
        // Another bundle of the same size under the same name, as an update installs it.
        std::fs::write(&next, "two").unwrap();
        std::fs::rename(&next, &bundle).unwrap();
        assert_eq!(builds(start), 2);
        std::fs::write(&missing, "").unwrap();
        assert_eq!(builds(start), 3);
        assert_eq!(builds(start + linux::LIFETIME), 4);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_kept_connector_outlives_the_runtime_and_thread_that_first_used_it() {
        let endpoint = endpoint(3);
        let root = native_tls::Certificate::from_der(&endpoint.certificate).unwrap();
        let slot = linux::Slot::new();
        let built = AtomicU32::new(0);
        let request = |host: &str| {
            let build = || {
                built.fetch_add(1, Ordering::Relaxed);
                native_tls::TlsConnector::builder()
                    .add_root_certificate(root.clone())
                    .build()
            };
            let connector = slot.get(&[], Instant::now(), build).unwrap();
            let client = client_builder()
                .no_proxy()
                .use_preconfigured_tls(connector)
                .build()
                .unwrap();
            let url = format!("https://{host}:{}/", endpoint.port);
            runtime().block_on(async { client.get(url).send().await?.text().await })
        };
        for _ in 0..2 {
            let reply = std::thread::scope(|scope| scope.spawn(|| request("localhost")).join());
            assert_eq!(reply.unwrap().unwrap(), "ok");
        }
        let error = request("127.0.0.1").unwrap_err();
        assert!(platform_store_refused(&error), "{error:?}");
        assert_eq!(built.load(Ordering::Relaxed), 1);
        endpoint.server.join().unwrap();
    }

    #[test]
    fn websocket_connections_verify_with_the_platform_store() {
        let endpoint = endpoint(1);
        let connector = websocket_connector().unwrap();
        assert!(matches!(connector, tokio_tungstenite::Connector::NativeTls(_)));
        let error = runtime()
            .block_on(tokio_tungstenite::connect_async_tls_with_config(
                format!("wss://localhost:{}/notify", endpoint.port),
                None,
                false,
                Some(connector),
            ))
            .unwrap_err();
        assert!(
            matches!(
                error,
                tokio_tungstenite::tungstenite::Error::Tls(
                    tokio_tungstenite::tungstenite::error::TlsError::Native(_)
                )
            ),
            "{error:?}"
        );
        endpoint.server.join().unwrap();
    }
}
