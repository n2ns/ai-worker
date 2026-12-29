//! How all requests go out.

/// On Android, a program can only use the certificates of the system through Java, so it brings those of
/// Mozilla.
pub fn client() -> reqwest::ClientBuilder {
    let builder = reqwest::Client::builder();
    #[cfg(target_os = "android")]
    let builder = {
        let roots = webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter();
        builder.tls_certs_only(roots.filter_map(|root| reqwest::Certificate::from_der(root).ok()))
    };
    builder
}
