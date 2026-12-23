use std::{env, fs, path::Path, process::Command, time::Duration};

use anyhow::{bail, ensure, Context, Result};
use reqwest::Client;
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Deserialize)]
struct Release {
    tag_name: String,
}

pub(super) async fn run() -> Result<()> {
    let target = match (env::consts::OS, env::consts::ARCH) {
        ("linux", "x86_64") => "linux-x86_64",
        ("linux", "aarch64") => "linux-aarch64",
        ("macos", "x86_64" | "aarch64") => "macos-universal",
        _ => bail!("no release binary for this platform"),
    };
    let client = Client::builder()
        .user_agent(concat!("health-mcp/", env!("CARGO_PKG_VERSION")))
        .https_only(true)
        .timeout(Duration::from_secs(120))
        .build()?;
    let release: Release = client
        .get("https://api.github.com/repos/cheng315ncu/Rust-Health-MCP-public/releases/latest")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let tag = release.tag_name;
    let latest = Version::parse(tag.strip_prefix('v').context("invalid release tag")?)?;
    let current = Version::parse(env!("CARGO_PKG_VERSION"))?;
    ensure!(latest.pre.is_empty(), "expected a stable release");
    if !latest.cmp_precedence(&current).is_gt() {
        println!("health-mcp {current} is up to date");
        return Ok(());
    }

    let name = format!("health-mcp-{tag}-{target}.tar.gz");
    let url = format!(
        "https://github.com/cheng315ncu/Rust-Health-MCP-public/releases/download/{tag}/{name}"
    );
    let checksum = client
        .get(format!("{url}.sha256"))
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let archive = client
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    install(&env::current_exe()?, &name, &archive, &checksum, &latest)?;
    println!("Upgraded health-mcp from {current} to {latest}. Restart any running server.");
    Ok(())
}

fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn install(exe: &Path, name: &str, archive: &[u8], checksum: &str, latest: &Version) -> Result<()> {
    let digest = sha256_hex(archive);
    ensure!(
        checksum.trim_end() == format!("{digest}  {name}"),
        "invalid SHA-256 checksum for {name}"
    );

    // Stage beside the executable so replacing it is a single atomic rename.
    let dir = exe.with_file_name(format!(".health-mcp-upgrade-{}", std::process::id()));
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(&dir)
        .context("cannot stage upgrade in the installation directory")?;
    let result = (|| -> Result<()> {
        fs::write(dir.join("release.tar.gz"), archive)?;
        let status = Command::new("tar")
            .current_dir(&dir)
            .args(["-xzf", "release.tar.gz", "health-mcp"])
            .status()
            .context("cannot run tar")?;
        let binary = dir.join("health-mcp");
        ensure!(
            status.success() && binary.symlink_metadata()?.is_file(),
            "invalid release archive"
        );
        let check = Command::new(&binary)
            .arg("--version")
            .output()
            .context("cannot run downloaded health-mcp")?;
        ensure!(
            check.status.success() && check.stdout == format!("health-mcp {latest}\n").as_bytes(),
            "unexpected downloaded version"
        );
        fs::rename(binary, exe).context("cannot replace health-mcp")
    })();
    let cleanup = fs::remove_dir_all(&dir)
        .with_context(|| format!("upgrade installed but could not remove {}", dir.display()));
    result.and(cleanup)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use clap::Parser;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn sha256_hex_matches_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn upgrade_is_standalone() {
        assert!(
            crate::Cli::try_parse_from(["health-mcp", "--upgrade"])
                .unwrap()
                .upgrade
        );
        assert!(matches!(
            crate::Cli::try_parse_from(["health-mcp", "upgrade"])
                .unwrap()
                .command,
            Some(crate::Command::Upgrade)
        ));
        assert!(crate::Cli::try_parse_from(["health-mcp", "--upgrade", "serve"]).is_err());
        assert!(crate::Cli::try_parse_from(["health-mcp", "upgrade", "serve"]).is_err());
        assert!(crate::Cli::try_parse_from(["health-mcp"]).is_err());
    }

    #[test]
    fn only_replaces_the_executable_after_verification() -> Result<()> {
        let dir = env::temp_dir().join(format!("health-mcp-upgrade-test-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let exe = dir.join("installed");
        fs::write(&exe, "original")?;
        let candidate = dir.join("health-mcp");
        fs::write(&candidate, "#!/bin/sh\necho health-mcp 1.2.3\n")?;
        fs::set_permissions(&candidate, fs::Permissions::from_mode(0o755))?;
        let name = "release.tar.gz";
        assert!(Command::new("tar")
            .current_dir(&dir)
            .args(["-czf", name, "health-mcp"])
            .status()?
            .success());
        let archive = fs::read(dir.join(name))?;
        let checksum = format!("{}  {name}\n", sha256_hex(&archive));
        let version = Version::new(1, 2, 3);
        assert!(install(&exe, name, b"corrupt", &checksum, &version).is_err());
        assert!(install(&exe, name, &archive, &checksum, &Version::new(1, 2, 4)).is_err());
        assert_eq!(fs::read_to_string(&exe)?, "original");
        install(&exe, name, &archive, &checksum, &version)?;
        assert_eq!(fs::read(&exe)?, fs::read(candidate)?);
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
