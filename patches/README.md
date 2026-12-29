# Patches

## mongodb-3.11.0.patch

Changes to the MongoDB Rust driver (crate `mongodb`, version 3.11.0) that mongot needs to behave
like the Java mongot:

- **x509 handshake:** the authentication sent along with the first `hello` now names its database
  (`db: "$external"`), as the drivers specification asks and as the driver's own SCRAM code does.
  Without it the server ignores that attempt, and every new connection needs another round trip.
- **x509 errors:** a refused login now carries the server's error code, name and message as the
  cause of the error. The driver replaced them by "Authentication failed", so the log did not say,
  for example, that the certificate has no user.
- **`Error::server_address()`:** tells which server sent an error. mongot shows the address in its
  error texts, as the Java driver does.
- **`TlsOptions::cert_key_pem`:** takes the client certificate and its key from memory. The driver
  only reads them from a file, and of the encrypted keys it knows PKCS#8 only. mongot decrypts
  every kind that the Java mongot does, and must not write the result to disk.

None of this is specific to mongot, so the changes should be proposed upstream. Remove the patch
once a release has them.

### How it is applied

`scripts/driver.sh` takes the crate as published on crates.io, checks its SHA-256, applies the
patch and leaves the result in `target/driver/mongodb`. `[patch.crates-io]` in `Cargo.toml` makes
cargo use that directory. Run the script once after a checkout and after `cargo clean`;
`scripts/image.sh` runs it by itself.

The script fails when `Cargo.toml` asks for another driver version or when the patch does not
apply exactly. To move to a new driver version, change the version in `Cargo.toml` and in the
script, set the new checksum, and update and rename the patch.
