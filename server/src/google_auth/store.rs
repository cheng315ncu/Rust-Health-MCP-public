use super::{Credentials, MAX_CREDENTIAL_BYTES};
use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};

/// OS lock covers refresh, auth, report writes and disconnect across processes.
/// Future serve ingestion must use this same owner, not a second token writer.
pub(super) struct CredentialStore {
    directory: PathBuf,
    _lock: File,
}

fn private_open(path: &Path, create: bool) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(create).create(create);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        let file = options
            .open(path)
            .context("cannot open protected Google state file")?;
        let metadata = file.metadata()?;
        // SAFETY: geteuid has no arguments or memory preconditions.
        let owner = unsafe { libc::geteuid() };
        if !metadata.is_file() || metadata.uid() != owner || metadata.mode() & 0o077 != 0 {
            bail!("Google state files must be owned by you, regular, and mode 0600");
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    bail!("protected Google credential storage currently requires a Unix platform")
}

pub(super) fn ensure_outside_checkout(directory: &Path, checkout: &Path) -> Result<()> {
    let checkout = match checkout.canonicalize() {
        Ok(checkout) => checkout,
        // Installed release binaries need not retain their build machine's checkout.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context("cannot resolve source checkout directory"),
    };
    if directory.starts_with(checkout) {
        bail!("Google credentials and reports must be outside this repository");
    }
    Ok(())
}

impl CredentialStore {
    pub(super) fn open(directory: PathBuf) -> Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{DirBuilderExt, MetadataExt};
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder
                .create(&directory)
                .context("cannot create Google state directory")?;
            let meta = fs::symlink_metadata(&directory)?;
            // SAFETY: geteuid has no arguments or memory preconditions.
            let owner = unsafe { libc::geteuid() };
            if !meta.is_dir() || meta.uid() != owner || meta.mode() & 0o077 != 0 {
                bail!("Google state directory must be owned by you, not a symlink, and mode 0700");
            }
        }
        let directory = directory
            .canonicalize()
            .context("cannot resolve Google state directory")?;
        ensure_outside_checkout(&directory, Path::new(env!("CARGO_MANIFEST_DIR")))?;
        let lock = private_open(&directory.join("credentials.lock"), true)?;
        lock.try_lock()
            .context("another Google command owns credentials; wait for it to finish")?;
        Ok(Self {
            directory,
            _lock: lock,
        })
    }

    pub(super) fn load(&self) -> Result<Option<Credentials>> {
        let path = self.directory.join("credentials.json");
        if !path.try_exists()? {
            return Ok(None);
        }
        let file = private_open(&path, false)?;
        let mut bytes = Vec::new();
        file.take(MAX_CREDENTIAL_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_CREDENTIAL_BYTES {
            bail!("Google state file is too large");
        }
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| anyhow::anyhow!("invalid Google state file; reconnect using google auth"))
    }

    pub(super) fn save(&self, credentials: &Credentials) -> Result<()> {
        self.write_json("credentials.json", credentials).map(drop)
    }

    pub(super) fn save_probe(&self, report: &serde_json::Value) -> Result<PathBuf> {
        self.write_json("probe.json", report)
    }

    fn write_json(&self, name: &str, value: &impl Serialize) -> Result<PathBuf> {
        let bytes =
            serde_json::to_vec_pretty(value).context("cannot serialize protected Google state")?;
        if name == "credentials.json" && bytes.len() as u64 > MAX_CREDENTIAL_BYTES {
            bail!("Google state file is too large");
        }
        let temporary = self
            .directory
            .join(format!(".{name}.{}.tmp", std::process::id()));
        let target = self.directory.join(name);
        let result: Result<()> = (|| {
            // An OS lock owns this directory. O_NOFOLLOW also rejects stale symlinks.
            let mut file = private_open(&temporary, true)?;
            file.set_len(0)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            fs::rename(&temporary, &target).context("cannot replace protected Google state")?;
            File::open(&self.directory)?.sync_all()?;
            Ok(())
        })();
        if let Err(error) = result {
            if let Err(cleanup) = fs::remove_file(&temporary) {
                if cleanup.kind() != std::io::ErrorKind::NotFound {
                    return Err(error).context(format!(
                        "cannot remove temporary Google state file: {cleanup}"
                    ));
                }
            }
            return Err(error);
        }
        Ok(target)
    }
}
