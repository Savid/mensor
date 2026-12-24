//! The built binary: the contract, TLS to a server, and that no credential is ever in a reply or a file.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_wire-harness");

fn harness(dir: &Path, args: &[&str]) -> Value {
    let out = Command::new(BIN)
        .arg("--dir")
        .arg(dir.join("s"))
        .arg("--json")
        .args(args)
        .env("SSL_CERT_FILE", dir.join("cert.pem"))
        .output()
        .unwrap();
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn the_binary_keeps_the_contract() {
    let report = harness_kit::conformance::check(Path::new(BIN));
    assert!(report.passed(), "{:#?}", report.failures());
}

/// A TLS server that sends back each request it gets as its answer's body, and a long tail, then closes, with a certificate it makes in
/// `dir`.
fn echo(dir: &Path) -> u16 {
    let made = Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
        ])
        .args([
            "-subj",
            "/CN=localhost",
            "-addext",
            "subjectAltName=DNS:localhost",
        ])
        .args([
            "-addext",
            "basicConstraints=critical,CA:FALSE",
            "-days",
            "2",
        ])
        .args(["-keyout", "key.pem", "-out", "cert.pem"])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(made.status.success(), "{made:?}");
    let certs = vec![CertificateDer::from_pem_file(dir.join("cert.pem")).unwrap()];
    let key = PrivateKeyDer::from_pem_file(dir.join("key.pem")).unwrap();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .unwrap();
    let config = Arc::new(config);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for tcp in listener.incoming().flatten() {
            let session = rustls::ServerConnection::new(Arc::clone(&config)).unwrap();
            let mut stream = rustls::StreamOwned::new(session, tcp);
            let mut request = Vec::new();
            let mut buffer = [0; 4096];
            while !request.ends_with(b"\r\n\r\n") {
                let read = stream.read(&mut buffer).unwrap();
                request.extend_from_slice(&buffer[..read]);
            }
            let head = b"HTTP/1.1 200 OK\r\nset-cookie: id=SECRET-cookie; Path=/\r\nconnection: close\r\n\r\n";
            stream.write_all(head).unwrap();
            stream.write_all(&request).unwrap();
            // Records of mixed sizes, as a server that writes pages and rows sends.
            for _ in 0..40 {
                stream.write_all(&[b'x'; 16 * 1024]).unwrap();
                stream.write_all(&[b'x'; 100]).unwrap();
            }
            stream.conn.send_close_notify();
            stream.flush().unwrap();
        }
    });
    port
}

#[test]
fn an_https_server_gets_its_own_host_and_no_reply_or_file_a_credential() {
    let dir = tempfile::tempdir().unwrap();
    let server = echo(dir.path());
    let relay = harness(
        dir.path(),
        &["relay", &format!("https://localhost:{server}")],
    );
    let port = u16::try_from(relay["facts"]["port"].as_u64().unwrap()).unwrap();
    let mut client = TcpStream::connect(("127.0.0.1", port)).unwrap();
    client
        .write_all(b"GET /me?api_key=SECRET-query HTTP/1.1\r\nHost: 127.0.0.1\r\nauthorization: Bearer SECRET-token\r\n\r\n")
        .unwrap();
    let mut answer = String::new();
    client.read_to_string(&mut answer).unwrap();
    // The server got all that was sent but the relay's own address.
    assert!(
        answer.contains(&format!("\r\nHost: localhost:{server}\r\n")),
        "{answer}"
    );
    assert!(answer.ends_with(&"x".repeat(40 * 16_484)));
    assert!(answer.contains("api_key=SECRET-query") && answer.contains("Bearer SECRET-token"));

    let mut said = String::new();
    for args in [
        &["show"][..],
        &["show", "1"],
        &["show", "1", "--part", "response"],
        &["stop"],
    ] {
        said.push_str(&harness(dir.path(), args).to_string());
    }
    assert!(said.contains("GET /me?api_key=[hidden "), "{said}");
    assert!(said.contains("authorization: Bearer [hidden "), "{said}");
    assert!(!said.contains("SECRET"), "{said}");
    for file in std::fs::read_dir(dir.path().join("s")).unwrap().flatten() {
        let held = std::fs::read(file.path()).unwrap();
        assert!(
            !String::from_utf8_lossy(&held).contains("SECRET"),
            "{file:?}"
        );
    }
}
