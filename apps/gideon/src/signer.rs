use camelot_crypto::KeyPair;
use std::{fs, io::Write, path::Path};

pub fn load_or_create_signer(path: &Path) -> Result<KeyPair, String> {
    if path.exists() {
        let raw = fs::read_to_string(path)
            .map_err(|error| format!("read Gideon signing key: {error}"))?;
        return KeyPair::from_secret_hex(raw.trim());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("create Gideon key directory: {error}"))?;
    }
    let signer = KeyPair::generate();
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|error| format!("create Gideon signing key: {error}"))?;
    file.write_all(signer.secret_key_hex().as_bytes())
        .map_err(|error| format!("write Gideon signing key: {error}"))?;
    file.write_all(b"\n")
        .map_err(|error| format!("finalize Gideon signing key: {error}"))?;
    file.sync_all()
        .map_err(|error| format!("sync Gideon signing key: {error}"))?;
    Ok(signer)
}
