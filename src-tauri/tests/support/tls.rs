#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tempfile::TempDir;

pub struct TestCerts {
    pub dir: TempDir,
    pub ca_cert: PathBuf,
    pub server_cert: PathBuf,
    pub server_key: PathBuf,
    pub client_cert: PathBuf,
    pub client_key: PathBuf,
    pub rogue_ca_cert: PathBuf,
    pub rogue_client_cert: PathBuf,
    pub rogue_client_key: PathBuf,
}

impl TestCerts {
    /// Issues an additional client certificate signed by the primary test CA.
    pub fn issue_client_cert(&self, common_name: &str, file_prefix: &str) -> (PathBuf, PathBuf) {
        let d = self.dir.path();
        let key_name = format!("{file_prefix}.key");
        let csr_name = format!("{file_prefix}.csr");
        let cert_name = format!("{file_prefix}.pem");
        let subj = format!("/CN={common_name}");
        run_openssl(
            &[
                "req",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-keyout",
                &key_name,
                "-out",
                &csr_name,
                "-subj",
                &subj,
            ],
            d,
        );
        run_openssl(
            &[
                "x509",
                "-req",
                "-in",
                &csr_name,
                "-CA",
                "ca.pem",
                "-CAkey",
                "ca.key",
                "-CAcreateserial",
                "-out",
                &cert_name,
                "-days",
                "1",
                "-extfile",
                "client.ext",
            ],
            d,
        );
        (d.join(cert_name), d.join(key_name))
    }
}

pub fn run_openssl(args: &[&str], dir: &Path) {
    let output = Command::new("openssl")
        .args(args)
        .current_dir(dir)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .expect("openssl binary must be available for mTLS loopback tests");
    if !output.status.success() {
        panic!(
            "openssl {:?} failed ({}): {}",
            args,
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

pub fn generate_test_certs() -> TestCerts {
    let dir = TempDir::new().expect("create temp cert dir");
    let d = dir.path();

    let server_ext = d.join("server.ext");
    std::fs::write(
        &server_ext,
        "basicConstraints=CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:localhost,IP:127.0.0.1\n",
    )
    .expect("write server ext");
    let client_ext = d.join("client.ext");
    std::fs::write(
        &client_ext,
        "basicConstraints=CA:FALSE\nkeyUsage=digitalSignature\nextendedKeyUsage=clientAuth\n",
    )
    .expect("write client ext");

    // Primary CA
    run_openssl(
        &[
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-keyout",
            "ca.key",
            "-out",
            "ca.pem",
            "-days",
            "1",
            "-subj",
            "/CN=FoxyTestCA",
        ],
        d,
    );

    // Server cert signed by primary CA
    run_openssl(
        &[
            "req",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-keyout",
            "server.key",
            "-out",
            "server.csr",
            "-subj",
            "/CN=localhost",
        ],
        d,
    );
    run_openssl(
        &[
            "x509",
            "-req",
            "-in",
            "server.csr",
            "-CA",
            "ca.pem",
            "-CAkey",
            "ca.key",
            "-CAcreateserial",
            "-out",
            "server.pem",
            "-days",
            "1",
            "-extfile",
            "server.ext",
        ],
        d,
    );

    // Valid client cert signed by primary CA
    run_openssl(
        &[
            "req",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-keyout",
            "client.key",
            "-out",
            "client.csr",
            "-subj",
            "/CN=worker-1",
        ],
        d,
    );
    run_openssl(
        &[
            "x509",
            "-req",
            "-in",
            "client.csr",
            "-CA",
            "ca.pem",
            "-CAkey",
            "ca.key",
            "-CAcreateserial",
            "-out",
            "client.pem",
            "-days",
            "1",
            "-extfile",
            "client.ext",
        ],
        d,
    );

    // Rogue CA + rogue client cert
    run_openssl(
        &[
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-keyout",
            "rogue_ca.key",
            "-out",
            "rogue_ca.pem",
            "-days",
            "1",
            "-subj",
            "/CN=RogueCA",
        ],
        d,
    );
    run_openssl(
        &[
            "req",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-keyout",
            "rogue_client.key",
            "-out",
            "rogue_client.csr",
            "-subj",
            "/CN=rogue-worker",
        ],
        d,
    );
    run_openssl(
        &[
            "x509",
            "-req",
            "-in",
            "rogue_client.csr",
            "-CA",
            "rogue_ca.pem",
            "-CAkey",
            "rogue_ca.key",
            "-CAcreateserial",
            "-out",
            "rogue_client.pem",
            "-days",
            "1",
            "-extfile",
            "client.ext",
        ],
        d,
    );

    TestCerts {
        ca_cert: d.join("ca.pem"),
        server_cert: d.join("server.pem"),
        server_key: d.join("server.key"),
        client_cert: d.join("client.pem"),
        client_key: d.join("client.key"),
        rogue_ca_cert: d.join("rogue_ca.pem"),
        rogue_client_cert: d.join("rogue_client.pem"),
        rogue_client_key: d.join("rogue_client.key"),
        dir,
    }
}
