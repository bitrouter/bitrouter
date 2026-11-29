//! Embed the build target and source revision without runtime Git discovery.
mod build_catalog;

use std::error::Error;
use std::path::PathBuf;

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo::rerun-if-env-changed=BITROUTER_BUILD_REVISION");
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR")?);
    build_catalog::generate(&manifest, &PathBuf::from(std::env::var("OUT_DIR")?))?;
    let explicit = match std::env::var("BITROUTER_BUILD_REVISION") {
        Ok(value) => Some(value),
        Err(std::env::VarError::NotPresent) => None,
        Err(error) => return Err(error.into()),
    };
    let vcs_path = manifest.join(".cargo_vcs_info.json");
    if vcs_path.try_exists()? {
        println!("cargo::rerun-if-changed={}", vcs_path.display());
    }
    let revision = source_revision(&vcs_path, explicit.as_deref())?;
    println!(
        "cargo::rustc-env=BRO_BUILD_TARGET={}",
        std::env::var("TARGET")?
    );
    println!(
        "cargo::rustc-env=BRO_BUILD_REVISION={}",
        revision.as_deref().unwrap_or_default()
    );
    Ok(())
}

fn source_revision(
    metadata_path: &std::path::Path,
    explicit: Option<&str>,
) -> Result<Option<String>, Box<dyn Error>> {
    let revision = match explicit {
        Some(value) => value.to_owned(),
        None => {
            let contents = match std::fs::read(metadata_path) {
                Ok(contents) => contents,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            let vcs: serde_json::Value = serde_json::from_slice(&contents)?;
            vcs["git"]["sha1"]
                .as_str()
                .ok_or("packaged VCS information has no Git revision")?
                .to_owned()
        }
    };
    if !(7..=64).contains(&revision.len()) || !revision.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err("build revision must contain 7 to 64 hexadecimal characters".into());
    }
    Ok(Some(revision.to_ascii_lowercase()))
}
