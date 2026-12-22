//! TLS material from PEM files that hold a certificate and its private key.

use std::path::Path;

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use cbc::cipher::block_padding::Pkcs7;
use cbc::cipher::{BlockCipher, BlockDecryptMut, KeyInit, KeyIvInit};
use md5::{Digest, Md5};
use pkcs8::LineEnding;
use tonic::transport::{Certificate, Identity, ServerTlsConfig};

use crate::log::OrCrash;
use crate::mongod::read_secret;

#[derive(Debug, thiserror::Error)]
pub enum TlsError {
    #[error("could not read {0}: {1}")]
    Read(String, std::io::Error),
    #[error("The certificate key-file at {0} is password-protected, a key-file-password is required")]
    NoPassword(String),
    #[error("could not decrypt the private key in {0}: {1}")]
    Decrypt(String, KeyError),
    #[error("the TLS material was rejected: {0}")]
    Rejected(#[from] tonic::transport::Error),
}

#[derive(Debug, thiserror::Error)]
pub enum KeyError {
    #[error("{0}")]
    Pkcs8(pkcs8::Error),
    #[error("malformed key or unknown cipher")]
    Malformed,
    #[error("wrong password")]
    WrongPassword,
}

/// The content of a PEM file with a certificate and its private key, which is decrypted if
/// needed (`SslContextFactory.createKmfFromCombinedPem`). Ends the process when the password
/// file cannot be read, as the reference does.
pub fn certificate_and_key(file: &str, password_file: Option<&str>) -> Result<String, TlsError> {
    let password = password_file.map(|path| read_secret(path).or_crash("failed to read tls certificate key file password"));
    let pem = read(file)?;
    let key = private_key(&pem).unwrap_or_default();
    let decrypt = match () {
        () if key.starts_with("-----BEGIN ENCRYPTED") => decrypt_pkcs8,
        () if key.contains("Proc-Type: 4,ENCRYPTED") => decrypt_traditional,
        () => return Ok(pem),
    };
    let password = password.filter(|password| !password.is_empty()).ok_or_else(|| TlsError::NoPassword(file.to_owned()))?;
    let decrypted = decrypt(key, &password).map_err(|e| TlsError::Decrypt(file.to_owned(), e))?;
    Ok(pem.replace(key, decrypted.trim_end()))
}

/// The TLS settings of a listener. With a CA file, clients must present a certificate it signed.
pub fn server(certificate_key_file: &str, password_file: Option<&str>, ca_file: Option<&str>) -> Result<ServerTlsConfig, TlsError> {
    let pem = certificate_and_key(certificate_key_file, password_file)?;
    let mut config = ServerTlsConfig::new().identity(Identity::from_pem(&pem, &pem));
    if let Some(ca_file) = ca_file {
        config = config.client_ca_root(Certificate::from_pem(read(ca_file)?));
    }
    // tonic checks the material only when a server starts, which is too late to report it well.
    tonic::transport::Server::builder().tls_config(config.clone())?;
    Ok(config)
}

fn read(file: &str) -> Result<String, TlsError> {
    std::fs::read_to_string(Path::new(file)).map_err(|e| TlsError::Read(file.to_owned(), e))
}

/// The PEM block of the private key, from its `BEGIN` line to its `END` line.
fn private_key(pem: &str) -> Option<&str> {
    let start = pem.get(..pem.find("PRIVATE KEY-----")?)?.rfind("-----BEGIN ")?;
    let block = pem.get(start..)?;
    let end = block.find("-----END ")?;
    let last_line = block.get(end..)?.lines().next()?;
    block.get(..end + last_line.len())
}

fn decrypt_pkcs8(block: &str, password: &str) -> Result<String, KeyError> {
    let decrypt = || {
        let (_, encrypted) = pkcs8::SecretDocument::from_pem(block)?;
        let key = pkcs8::EncryptedPrivateKeyInfo::try_from(encrypted.as_bytes())?.decrypt(password)?;
        Ok(key.to_pem("PRIVATE KEY", LineEnding::LF)?.to_string())
    };
    decrypt().map_err(KeyError::Pkcs8)
}

/// The format of OpenSSL before PKCS#8: the cipher and the IV are in a header, and the key is
/// made of MD5 digests over the password and the first 8 bytes of the IV.
fn decrypt_traditional(block: &str, password: &str) -> Result<String, KeyError> {
    let malformed = KeyError::Malformed;
    let (first_line, rest) = block.split_once('\n').ok_or(malformed)?;
    let label = first_line.trim_matches(['-', '\r']).trim_start_matches("BEGIN ");
    let lines = || rest.lines().map(str::trim);
    let info = lines().find_map(|line| line.strip_prefix("DEK-Info: ")).ok_or(KeyError::Malformed)?;
    let (cipher, iv) = info.split_once(',').ok_or(KeyError::Malformed)?;
    let iv = hex::decode(iv).map_err(|_e| KeyError::Malformed)?;
    let body: String = lines().filter(|line| !line.contains([':', '-'])).collect();
    let body = BASE64_STANDARD.decode(body).map_err(|_e| KeyError::Malformed)?;
    let mut key = Vec::new();
    let mut digest = Vec::new();
    while key.len() < 32 {
        digest = Md5::new().chain_update(digest).chain_update(password).chain_update(iv.get(..8).unwrap_or(&iv)).finalize().to_vec();
        key.extend(&digest);
    }
    let der = match cipher {
        "AES-128-CBC" => decrypt_cbc::<aes::Aes128>(&key, &iv, &body),
        "AES-192-CBC" => decrypt_cbc::<aes::Aes192>(&key, &iv, &body),
        "AES-256-CBC" => decrypt_cbc::<aes::Aes256>(&key, &iv, &body),
        "DES-EDE3-CBC" => decrypt_cbc::<des::TdesEde3>(&key, &iv, &body),
        _ => Err(KeyError::Malformed),
    }?;
    pkcs8::der::pem::encode_string(label, LineEnding::LF, &der).map_err(|_e| KeyError::Malformed)
}

/// Uses as much of `key` as the cipher takes.
fn decrypt_cbc<C>(key: &[u8], iv: &[u8], body: &[u8]) -> Result<Vec<u8>, KeyError>
where
    C: BlockDecryptMut + BlockCipher + KeyInit,
{
    let key = key.get(..C::key_size()).unwrap_or_default();
    let decryptor = cbc::Decryptor::<C>::new_from_slices(key, iv).map_err(|_e| KeyError::Malformed)?;
    decryptor.decrypt_padded_vec_mut::<Pkcs7>(body).map_err(|_e| KeyError::WrongPassword)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use rstest::rstest;

    use super::*;

    /// One P-256 key as OpenSSL 3 writes it: four times as encrypted PKCS#8 (PBKDF2 with SHA-256
    /// and with SHA-1, 3DES, scrypt) and four times in the older format (AES-128, AES-192,
    /// AES-256, 3DES), all with the password `right`; then not encrypted in both formats.
    const KEYS: &str = include_str!("../tests/keys/keys.pem");
    const CERTIFICATE: &str = "-----BEGIN CERTIFICATE-----\nMA==\n-----END CERTIFICATE-----\n";

    fn key(at: usize) -> String {
        format!("-----BEGIN {}", KEYS.split("-----BEGIN ").nth(at + 1).unwrap())
    }

    /// Writes the certificate with the key at `at`, and the password file, and reads them back.
    fn load(at: usize, password: Option<&str>) -> Result<String, TlsError> {
        let directory = std::env::temp_dir().join(format!("mongot-key-{}", bson::oid::ObjectId::new()));
        std::fs::create_dir(&directory).unwrap();
        let path = |name: &str| directory.join(name).to_str().unwrap().to_owned();
        std::fs::write(path("pem"), format!("{CERTIFICATE}{}", key(at))).unwrap();
        let password_file = password.map(|password| {
            std::fs::write(path("password"), password).unwrap();
            std::fs::set_permissions(path("password"), std::fs::Permissions::from_mode(0o600)).unwrap();
            path("password")
        });
        let loaded = certificate_and_key(&path("pem"), password_file.as_deref());
        std::fs::remove_dir_all(directory).unwrap();
        loaded
    }

    #[rstest]
    #[case::pkcs8([0, 1, 2, 3], 8)]
    #[case::older([4, 5, 6, 7], 9)]
    fn an_encrypted_key_is_decrypted(#[case] encrypted: [usize; 4], #[case] plain: usize) {
        for at in encrypted {
            assert_eq!(load(at, Some("right\n")).unwrap(), format!("{CERTIFICATE}{}", key(plain)), "key {at}");
        }
    }

    #[rstest]
    fn a_key_that_is_not_encrypted_needs_no_password(#[values(8, 9)] at: usize, #[values(None, Some("any"))] password: Option<&str>) {
        assert_eq!(load(at, password).unwrap(), format!("{CERTIFICATE}{}", key(at)));
    }

    #[rstest]
    fn an_encrypted_key_needs_its_password(#[values(0, 6)] at: usize) {
        assert!(matches!(load(at, Some("wrong")), Err(TlsError::Decrypt(..))));
        let missing = [load(at, None), load(at, Some(""))].map(|loaded| loaded.unwrap_err().to_string());
        assert!(missing.iter().all(|text| text.ends_with("is password-protected, a key-file-password is required")), "{missing:?}");
    }
}
