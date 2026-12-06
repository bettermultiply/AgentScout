use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::net::TcpStream;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{Accepted, Acceptor};
use rustls::{ClientConfig, RootCertStore, ServerConfig};

use crate::runtime::launch_plan::{LaunchFragment, MountEntry};

const MAX_HELLO: usize = 64 * 1024;
const MAX_CERTIFICATES: usize = 64;
const HTTP11: &[u8] = b"http/1.1";

pub(super) struct Ca {
    directory: tempfile::TempDir,
    cache: Mutex<VecDeque<(String, Arc<ServerConfig>)>>,
    provider: Arc<CryptoProvider>,
    pub(super) client: Arc<ClientConfig>,
}

impl Ca {
    pub(super) fn new(state: &Path) -> io::Result<Self> {
        let system = [
            "/etc/ssl/certs/ca-certificates.crt",
            "/etc/pki/tls/certs/ca-bundle.crt",
            "/etc/ssl/cert.pem",
        ]
        .into_iter()
        .find_map(|path| fs::read(path).ok())
        .ok_or_else(|| io::Error::other("no system certificate bundle"))?;
        let mut roots = RootCertStore::empty();
        roots.add_parsable_certificates(CertificateDer::pem_slice_iter(&system).flatten());
        if roots.is_empty() {
            return Err(io::Error::other("system certificate bundle is empty"));
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut client = ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(io::Error::other)?
            .with_root_certificates(roots)
            .with_no_client_auth();
        client.alpn_protocols = vec![HTTP11.to_vec()];

        let directory = tempfile::Builder::new()
            .prefix("net-ca-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(state)?;
        private_file(&directory.path().join("ca.key"))?;
        openssl(
            directory.path(),
            &[
                "req",
                "-new",
                "-x509",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:P-256",
                "-nodes",
                "-days",
                "7",
                "-subj",
                "/CN=AScout Runtime CA",
                "-keyout",
                "ca.key",
                "-out",
                "ca.pem",
                "-addext",
                "basicConstraints=critical,CA:TRUE,pathlen:0",
                "-addext",
                "keyUsage=critical,keyCertSign,cRLSign",
            ],
        )?;
        let mut bundle = system;
        bundle.push(b'\n');
        bundle.extend(fs::read(directory.path().join("ca.pem"))?);
        fs::write(directory.path().join("bundle.pem"), bundle)?;
        Ok(Self {
            directory,
            cache: Mutex::new(VecDeque::new()),
            provider,
            client: Arc::new(client),
        })
    }

    pub(super) fn holder_fragment(&self) -> LaunchFragment {
        let mut fragment = LaunchFragment::default();
        let name = self.directory.path().file_name().unwrap().to_string_lossy();
        // The holder mounts a fresh writable /dev before installing child binds.
        let target = format!("/dev/ascout-{name}.pem");
        fragment.mounts.push(MountEntry::RoBind {
            source: self.directory.path().join("bundle.pem"),
            target: target.clone().into(),
        });
        for name in [
            "SSL_CERT_FILE",
            "REQUESTS_CA_BUNDLE",
            "NODE_EXTRA_CA_CERTS",
            "CURL_CA_BUNDLE",
        ] {
            fragment.env.insert(name.into(), target.clone());
        }
        fragment
    }

    pub(super) fn server(&self, host: &str) -> io::Result<Arc<ServerConfig>> {
        let mut cache = self.cache.lock().unwrap();
        if let Some(index) = cache.iter().position(|(name, _)| name == host) {
            let entry = cache.remove(index).unwrap();
            let config = entry.1.clone();
            cache.push_back(entry);
            return Ok(config);
        }
        let config = self.sign(host)?;
        if cache.len() == MAX_CERTIFICATES {
            cache.pop_front();
        }
        cache.push_back((host.into(), config.clone()));
        Ok(config)
    }

    fn sign(&self, host: &str) -> io::Result<Arc<ServerConfig>> {
        if super::http::dns_name(host).as_deref() != Some(host) {
            return Err(io::Error::other("invalid certificate DNS name"));
        }
        let leaf = tempfile::tempdir_in(self.directory.path())?;
        let dir = leaf.path();
        private_file(&dir.join("leaf.key"))?;
        fs::write(
            dir.join("extensions"),
            format!(
                "basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:{host}\n"
            ),
        )?;
        openssl(
            dir,
            &[
                "req",
                "-new",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:P-256",
                "-nodes",
                "-subj",
                "/CN=AScout Runtime leaf",
                "-keyout",
                "leaf.key",
                "-out",
                "leaf.csr",
            ],
        )?;
        let mut random = [0; 16];
        fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
        let serial = format!(
            "0x01{}",
            random
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        );
        openssl(
            dir,
            &[
                "x509",
                "-req",
                "-in",
                "leaf.csr",
                "-CA",
                "../ca.pem",
                "-CAkey",
                "../ca.key",
                "-set_serial",
                &serial,
                "-days",
                "1",
                "-extfile",
                "extensions",
                "-out",
                "leaf.pem",
            ],
        )?;
        let cert = CertificateDer::from_pem_file(dir.join("leaf.pem")).map_err(io::Error::other)?;
        let key = PrivateKeyDer::from_pem_file(dir.join("leaf.key")).map_err(io::Error::other)?;
        let mut config = ServerConfig::builder_with_provider(self.provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(io::Error::other)?
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .map_err(io::Error::other)?;
        config.alpn_protocols = vec![HTTP11.to_vec()];
        Ok(Arc::new(config))
    }
}

fn private_file(path: &Path) -> io::Result<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    Ok(())
}

fn openssl(directory: &Path, args: &[&str]) -> io::Result<()> {
    let mut command = Command::new("/usr/bin/openssl");
    command
        .env_clear()
        .env("OPENSSL_CONF", "/dev/null")
        .current_dir(directory)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        command.pre_exec(|| {
            libc::umask(0o077);
            Ok(())
        });
    }
    let status = command.status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "openssl {} exited with {status}",
            args[0]
        )))
    }
}

pub(super) fn hello(socket: &TcpStream, deadline: Instant) -> (io::Result<Accepted>, Vec<u8>) {
    let mut acceptor = Acceptor::default();
    let mut reader = RecordingReader {
        socket,
        bytes: Vec::new(),
        deadline,
    };
    let accepted = loop {
        match acceptor.accept() {
            Ok(Some(hello)) => break Ok(hello),
            Ok(None) => (),
            Err((error, _)) => break Err(io::Error::other(error)),
        }
        match acceptor.read_tls(&mut reader) {
            Ok(0) => {
                break Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "incomplete TLS ClientHello",
                ));
            }
            Ok(_) => (),
            Err(error) => break Err(error),
        }
    };
    (accepted, reader.bytes)
}

struct RecordingReader<'a> {
    socket: &'a TcpStream,
    bytes: Vec<u8>,
    deadline: Instant,
}

impl Read for RecordingReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let size = buf.len().min(MAX_HELLO - self.bytes.len());
        if size == 0 {
            return Err(io::Error::other("TLS ClientHello exceeds limit"));
        }
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        self.socket
            .set_read_timeout(Some(remaining.max(Duration::from_millis(1))))?;
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "TLS ClientHello timed out",
            ));
        }
        let count = self.socket.read(&mut buf[..size])?;
        self.bytes.extend_from_slice(&buf[..count]);
        Ok(count)
    }
}
