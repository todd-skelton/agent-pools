//! The splitter's optional second listener: the pool's OpenAI models in the signed-in desktop
//! app's Code picker (`pools_gateway::desktop_picker`). Enabled by `desktopPicker` in
//! `splitter.json`. Its CA is its own, name-constrained to claude.ai with no intermediates, so
//! trusting it cannot vouch for any other host. Nothing here touches a trust store or proxy setting.
use super::private;
use pools_gateway::claude_split::Observe;
use pools_gateway::desktop_picker::{self, Handle, Proxy, Row};
use pools_gateway::model_catalog::Catalog;
use rcgen::{BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, GeneralSubtree, IsCa, KeyPair, KeyUsagePurpose, NameConstraints};
use serde_json::Value;
use std::path::Path;
use time::{Duration, OffsetDateTime};

pub const CERTS: &str = "desktop-picker-certs";

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub port: u16,
    pub surfaces: Vec<String>,
}

/// `"desktopPicker": {"port": 8327, "surfaces": ["code", "ccd"]}`; absent or `false` is off.
pub fn settings(splitter: &Value, splitter_port: u16) -> Result<Option<Settings>, &'static str> {
    let c = match splitter.get("desktopPicker") {
        None | Some(Value::Null | Value::Bool(false)) => return Ok(None),
        Some(c) => c,
    };
    let bad = "Invalid splitter.json desktopPicker: use {\"port\": <1024-65535, not the splitter's>, \"surfaces\": [\"code\", \"ccd\"]}";
    let port = c["port"].as_u64().filter(|p| (1024..=65535).contains(p) && *p != u64::from(splitter_port)).ok_or(bad)? as u16;
    let surfaces = match c.get("surfaces") {
        None => vec!["code".into(), "ccd".into()],
        Some(s) => {
            let s: Vec<String> = s.as_array().ok_or(bad)?.iter().map(|v| v.as_str().filter(|v| !v.is_empty()).map(str::to_ascii_lowercase)).collect::<Option<_>>().ok_or(bad)?;
            if s.is_empty() {
                return Err(bad);
            }
            s
        }
    };
    if c.as_object().is_none_or(|o| o.keys().any(|k| k != "port" && k != "surfaces")) {
        return Err(bad);
    }
    Ok(Some(Settings { port, surfaces }))
}

fn bad(_: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::other("Invalid desktop picker certificate/key; trust was not replaced")
}

/// A one-year CA valid only for claude.ai (and its subdomains), and a 30-day claude.ai leaf,
/// renewed when fewer than seven days remain.
pub fn ensure(profile: &Path) -> std::io::Result<tokio_rustls::TlsAcceptor> {
    let certs = profile.join(CERTS);
    private::directory(&certs)?;
    let (ca_path, ca_key_path) = (certs.join("ca.pem"), certs.join("ca-key.pem"));
    if !ca_path.exists() {
        if ca_key_path.exists() {
            return Err(bad("orphan CA key"));
        }
        let key = KeyPair::generate().map_err(bad)?;
        let mut params = CertificateParams::new(Vec::<String>::new()).map_err(bad)?;
        params.distinguished_name.push(DnType::CommonName, "Agent Pools desktop picker CA (claude.ai only)");
        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        params.name_constraints = Some(NameConstraints {
            permitted_subtrees: vec![GeneralSubtree::DnsName(desktop_picker::HOST.into())],
            excluded_subtrees: vec![],
        });
        params.not_before = OffsetDateTime::now_utc() - Duration::minutes(5);
        params.not_after = OffsetDateTime::now_utc() + Duration::days(365);
        let cert = params.self_signed(&key).map_err(bad)?;
        private::write(&ca_key_path, key.serialize_pem().as_bytes())?;
        private::write(&ca_path, cert.pem().as_bytes())?;
    }
    let ca_pem = std::fs::read_to_string(&ca_path)?;
    let now = OffsetDateTime::now_utc();
    if super::certificates::expires(ca_pem.as_bytes())? < (now + Duration::days(8)).unix_timestamp() {
        return Err(std::io::Error::other("Desktop picker CA expires soon; remove its trust and desktop-picker-certs, then reinitialize"));
    }
    let (cert_path, key_path) = (certs.join("server.pem"), certs.join("server-key.pem"));
    let renew = !key_path.exists()
        || std::fs::read(&cert_path).ok().and_then(|b| super::certificates::expires(&b).ok()).is_none_or(|exp| exp < (now + Duration::days(7)).unix_timestamp());
    if renew {
        let ca_key = KeyPair::from_pem(&std::fs::read_to_string(&ca_key_path)?).map_err(bad)?;
        let issuer = CertificateParams::from_ca_cert_pem(&ca_pem).map_err(bad)?.self_signed(&ca_key).map_err(bad)?;
        let key = if key_path.exists() { KeyPair::from_pem(&std::fs::read_to_string(&key_path)?).map_err(bad)? } else { KeyPair::generate().map_err(bad)? };
        let mut params = CertificateParams::new(vec![desktop_picker::HOST.into()]).map_err(bad)?;
        params.distinguished_name.push(DnType::CommonName, desktop_picker::HOST);
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        params.not_before = now - Duration::minutes(5);
        params.not_after = now + Duration::days(30);
        let cert = params.signed_by(&key, &issuer, &ca_key).map_err(bad)?;
        private::write(&key_path, key.serialize_pem().as_bytes())?;
        private::write(&cert_path, cert.pem().as_bytes())?;
    }
    crate::live::tls::acceptor(&std::fs::read(cert_path)?, &std::fs::read(key_path)?)
}

/// Binds the loopback listener and builds the app. Errors carry no paths or secrets.
pub async fn prepare(
    profile: &Path,
    settings: &Settings,
    catalog: Option<&Catalog>,
    observe: Observe,
) -> Result<(tokio::net::TcpListener, corten::App<Proxy>, Handle), &'static str> {
    let rows = catalog.map(Row::openai).unwrap_or_default();
    if rows.is_empty() {
        return Err("NO_OPENAI_MODELS");
    }
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", settings.port)).await.map_err(|_| "PORT_UNAVAILABLE")?;
    let tls = ensure(profile).map_err(|_| "CERTIFICATE_FAILED")?;
    let mut cfg = desktop_picker::Config::new(tls, rows, settings.port);
    cfg.surfaces = settings.surfaces.clone();
    cfg.observe = observe;
    let (app, handle) = desktop_picker::app(cfg).map_err(|_| "INVALID_CONFIG")?;
    Ok((listener, app, handle))
}

/// Serves until the splitter stops; ending on its own never stops the splitter.
pub async fn serve(listener: tokio::net::TcpListener, app: corten::App<Proxy>) -> Result<(), &'static str> {
    desktop_picker::serve(listener, app).await.map_err(|_| "SERVE_FAILED")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn settings_are_opt_in_and_strict() {
        assert_eq!(settings(&json!({}), 8326), Ok(None));
        assert_eq!(settings(&json!({"desktopPicker":false}), 8326), Ok(None));
        assert_eq!(
            settings(&json!({"desktopPicker":{"port":8327}}), 8326),
            Ok(Some(Settings { port: 8327, surfaces: vec!["code".into(), "ccd".into()] }))
        );
        assert_eq!(settings(&json!({"desktopPicker":{"port":8327,"surfaces":["CODE"]}}), 8326).unwrap().unwrap().surfaces, ["code"]);
        for bad in [
            json!({"desktopPicker":true}),
            json!({"desktopPicker":{"port":8326}}),
            json!({"desktopPicker":{"port":80}}),
            json!({"desktopPicker":{"port":8327,"surfaces":[]}}),
            json!({"desktopPicker":{"port":8327,"surfaces":[""]}}),
            json!({"desktopPicker":{"port":8327,"hosts":["example.com"]}}),
        ] {
            assert!(settings(&bad, 8326).is_err(), "{bad}");
        }
    }

    #[test]
    fn ca_is_constrained_to_claude_ai() {
        let dir = std::env::temp_dir().join(format!("pools-desktop-picker-{}", uuid::Uuid::new_v4()));
        private::directory(&dir).unwrap();
        ensure(&dir).unwrap();
        let pem = std::fs::read(dir.join(CERTS).join("ca.pem")).unwrap();
        let (_, p) = x509_parser::pem::parse_x509_pem(&pem).unwrap();
        let (_, cert) = x509_parser::parse_x509_certificate(&p.contents).unwrap();
        let nc = cert.name_constraints().unwrap().expect("name constraints").value;
        assert!(nc.excluded_subtrees.is_none());
        let permitted = nc.permitted_subtrees.as_ref().unwrap();
        assert_eq!(permitted.len(), 1);
        assert!(matches!(permitted[0].base, x509_parser::extensions::GeneralName::DNSName("claude.ai")));
        assert_eq!(cert.basic_constraints().unwrap().unwrap().value.path_len_constraint, Some(0));
        let leaf = std::fs::read(dir.join(CERTS).join("server.pem")).unwrap();
        let (_, p) = x509_parser::pem::parse_x509_pem(&leaf).unwrap();
        let (_, leaf) = x509_parser::parse_x509_certificate(&p.contents).unwrap();
        assert_eq!(leaf.issuer(), cert.subject());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
