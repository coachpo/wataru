//! 在管理器提供的空目录中创建独立出口身份。CA 签发密钥不落盘。

use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair,
    KeyUsagePurpose,
};
use std::{env, error::Error, fs::OpenOptions, io::Write, os::unix::fs::OpenOptionsExt};
use time::{Duration, OffsetDateTime};

fn save(file: &str, pem: &str) -> std::io::Result<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(file)?
        .write_all(pem.as_bytes())
}

fn main() -> Result<(), Box<dyn Error>> {
    let name = env::args().nth(1).ok_or("missing TLS server name")?;
    let now = OffsetDateTime::now_utc();
    let mut issuer = CertificateParams::new(Vec::new())?;
    issuer.not_before = now - Duration::days(1);
    issuer.not_after = now + Duration::days(3650);
    issuer.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    issuer
        .distinguished_name
        .push(DnType::CommonName, "TwinFerry Exit CA");
    issuer.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let signing_key = KeyPair::generate()?;
    let ca = issuer.self_signed(&signing_key)?;

    let mut server = CertificateParams::new(vec![name.clone()])?;
    server.not_before = now - Duration::days(1);
    server.not_after = now + Duration::days(365);
    server.distinguished_name.push(DnType::CommonName, name);
    server.key_usages.push(KeyUsagePurpose::DigitalSignature);
    server
        .extended_key_usages
        .push(ExtendedKeyUsagePurpose::ServerAuth);
    server.use_authority_key_identifier_extension = true;
    let key = KeyPair::generate()?;
    let certificate = server.signed_by(&key, &ca, &signing_key)?;
    save("ca.pem", &ca.pem())?;
    save("server-chain.pem", &certificate.pem())?;
    save("server-key.pem", &key.serialize_pem())?;
    Ok(())
}
