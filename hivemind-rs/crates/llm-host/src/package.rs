//! Backend packages: a zip holding one backend module and the engine files it runs with.
//!
//! A package is trusted in three steps, each against the signed catalog: the zip's size and SHA-256 match
//! the catalog pin; the manifest inside the zip matches the manifest digest the catalog pins; and every
//! file the manifest lists is present, of the listed size and SHA-256, and nothing else is. Only then is
//! the package unpacked into the store, under a name that includes the package digest.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use hivemind_llm_runtime::manifest::MANIFEST_SCHEMA;
use hivemind_llm_runtime::{parse_pinned, sha256_file, FileDigest, ManifestError, RuntimeManifest};
use hivemind_model_catalog::{BackendEntry, PackagePin};
use sha2::{Digest, Sha256};
use zip::ZipArchive;

/// The entry inside every package that lists the other files.
pub const MANIFEST_ENTRY: &str = "manifest.json";
/// Largest manifest a package may carry.
const MAX_MANIFEST_BYTES: u64 = 1 << 20;
/// Largest number of files a package may list.
const MAX_PACKAGE_FILES: usize = 512;
/// Copy buffer for extraction.
const COPY_BUFFER_BYTES: usize = 64 * 1024;

/// Reasons a package is refused or cannot be installed.
#[derive(Debug, thiserror::Error)]
pub enum PackageError {
    #[error("file error: {0}")]
    Io(#[from] std::io::Error),
    #[error("the package is not a valid zip archive: {0}")]
    Archive(String),
    #[error("the package does not match the catalog: {0}")]
    Mismatch(String),
    #[error("the package is refused: {0}")]
    Refused(String),
    #[error(transparent)]
    Manifest(#[from] ManifestError),
}

/// Where a package file is kept until it is installed.
#[must_use]
pub fn package_path(store: &Path, package: &PackagePin) -> PathBuf {
    store.join("packages").join(&package.file_name)
}

/// The directory that holds every installed version of one backend.
#[must_use]
pub fn install_root(store: &Path, backend_id: &str) -> PathBuf {
    store.join("backends").join(backend_id)
}

/// The directory one backend package is installed in. The name is the package digest, so a new package
/// never overwrites an installed one in place.
#[must_use]
pub fn install_dir(store: &Path, backend: &BackendEntry) -> PathBuf {
    install_root(store, &backend.backend_id).join(&backend.package.sha256)
}

fn manifest_record(store: &Path, backend: &BackendEntry) -> PathBuf {
    install_root(store, &backend.backend_id)
        .join(format!("{}.manifest.json", backend.package.sha256))
}

/// Checks the package file's size and SHA-256 against the catalog pin.
pub fn verify_package_file(path: &Path, pin: &PackagePin) -> Result<(), PackageError> {
    let (size, digest) = sha256_file(path)?;
    if size != pin.size_bytes || digest != pin.sha256 {
        return Err(PackageError::Mismatch(
            "the package bytes do not match the catalog digest".to_owned(),
        ));
    }
    Ok(())
}

/// The install directory of `backend`, when it is already unpacked and still matches its manifest.
#[must_use]
pub fn verified_install(store: &Path, backend: &BackendEntry) -> Option<PathBuf> {
    let dir = install_dir(store, backend);
    let bytes = fs::read(manifest_record(store, backend)).ok()?;
    let manifest = parse_pinned(&bytes, &backend.package.manifest_sha256).ok()?;
    manifest.verify_dir(&dir).ok()?;
    Some(dir)
}

/// The program in a backend's package that computes some of a model's layers.
pub(crate) fn layer_engine_file() -> String {
    format!("layer-engine{}", std::env::consts::EXE_SUFFIX)
}

/// Unpacks a package into the store after checking it against the catalog. Returns the install directory.
/// Nothing is left behind on failure.
pub fn install_package(
    store: &Path,
    backend: &BackendEntry,
    zip_path: &Path,
) -> Result<PathBuf, PackageError> {
    verify_package_file(zip_path, &backend.package)?;
    let mut archive = ZipArchive::new(File::open(zip_path)?)
        .map_err(|error| PackageError::Archive(error.to_string()))?;
    let manifest_bytes = read_manifest(&mut archive)?;
    let manifest = parse_pinned(&manifest_bytes, &backend.package.manifest_sha256)?;
    if manifest.files.len() > MAX_PACKAGE_FILES {
        return Err(PackageError::Refused(
            "the manifest lists too many files".to_owned(),
        ));
    }
    for (role, name) in [
        ("module library", &backend.module.library_file),
        ("engine", &backend.module.engine_file),
    ] {
        if !manifest.files.contains_key(name) {
            return Err(PackageError::Refused(format!(
                "the manifest does not list the {role} `{name}`"
            )));
        }
    }

    let root = install_root(store, &backend.backend_id);
    fs::create_dir_all(&root)?;
    let staging = root.join(format!(".staging-{}", backend.package.sha256));
    if staging.exists() {
        fs::remove_dir_all(&staging)?;
    }
    fs::create_dir_all(&staging)?;
    let unpacked = extract_listed(&mut archive, &manifest, &staging)
        .and_then(|()| manifest.verify_dir(&staging).map_err(PackageError::from));
    if let Err(error) = unpacked {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }
    if let Err(error) = mark_engine_executable(&staging, &backend.module.engine_file) {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }

    let target = install_dir(store, backend);
    if target.exists() {
        fs::remove_dir_all(&target)?;
    }
    fs::rename(&staging, &target)?;
    fs::write(manifest_record(store, backend), &manifest_bytes)?;
    Ok(target)
}

/// Zip entries carry no Unix permission bits, so extraction leaves the engine without an execute bit and
/// the host cannot start it. Only the engines are made executable; the module library is only loaded.
#[cfg(unix)]
fn mark_engine_executable(dir: &Path, engine_file: &str) -> Result<(), PackageError> {
    use std::os::unix::fs::PermissionsExt;
    for name in [engine_file, &layer_engine_file()] {
        let path = dir.join(name);
        // A package may come without the layer engine; it then cannot share a model.
        if path.is_file() {
            fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn mark_engine_executable(_dir: &Path, _engine_file: &str) -> Result<(), PackageError> {
    Ok(())
}

fn read_manifest(archive: &mut ZipArchive<File>) -> Result<Vec<u8>, PackageError> {
    let entry = archive
        .by_name(MANIFEST_ENTRY)
        .map_err(|_| PackageError::Refused("the package has no manifest".to_owned()))?;
    if entry.size() > MAX_MANIFEST_BYTES {
        return Err(PackageError::Refused(
            "the manifest is too large".to_owned(),
        ));
    }
    let mut bytes = Vec::new();
    entry.take(MAX_MANIFEST_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(PackageError::Refused(
            "the manifest is too large".to_owned(),
        ));
    }
    Ok(bytes)
}

/// Writes every file the manifest lists into `dir`, checking each against its listed size and digest. Any
/// entry the manifest does not list, any link, any directory, and any duplicate is refused.
fn extract_listed(
    archive: &mut ZipArchive<File>,
    manifest: &RuntimeManifest,
    dir: &Path,
) -> Result<(), PackageError> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for index in 0..archive.len() {
        let mut entry = archive
            .by_index(index)
            .map_err(|error| PackageError::Archive(error.to_string()))?;
        if entry.encrypted() {
            return Err(PackageError::Refused(
                "encrypted entries are not accepted".to_owned(),
            ));
        }
        let raw = entry.name_raw();
        if raw.contains(&0) {
            return Err(PackageError::Refused(
                "an entry name holds a NUL byte".to_owned(),
            ));
        }
        let name = std::str::from_utf8(raw)
            .map_err(|_| PackageError::Refused("an entry name is not UTF-8".to_owned()))?
            .to_owned();
        if entry.is_symlink() {
            return Err(PackageError::Refused(format!("`{name}` is a link")));
        }
        if name == MANIFEST_ENTRY {
            continue;
        }
        if entry.is_dir() {
            return Err(PackageError::Refused(format!(
                "`{name}` is a directory; packages are flat"
            )));
        }
        let digest: &FileDigest = manifest.files.get(&name).ok_or_else(|| {
            PackageError::Refused(format!("`{name}` is not listed in the manifest"))
        })?;
        if !seen.insert(name.clone()) {
            return Err(PackageError::Refused(format!("`{name}` appears twice")));
        }
        if entry.size() != digest.size {
            return Err(PackageError::Refused(format!(
                "`{name}` is not the listed size"
            )));
        }
        let mut out = File::create(dir.join(&name))?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; COPY_BUFFER_BYTES];
        let mut copied = 0u64;
        loop {
            let read = entry.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            copied += read as u64;
            if copied > digest.size {
                return Err(PackageError::Refused(format!(
                    "`{name}` is larger than listed"
                )));
            }
            hasher.update(&buffer[..read]);
            out.write_all(&buffer[..read])?;
        }
        out.sync_all()?;
        if copied != digest.size || hex::encode(hasher.finalize()) != digest.sha256 {
            return Err(PackageError::Refused(format!(
                "`{name}` does not match its listed digest"
            )));
        }
    }
    for name in manifest.files.keys() {
        if !seen.contains(name) {
            return Err(PackageError::Refused(format!(
                "the package does not contain `{name}`"
            )));
        }
    }
    Ok(())
}

/// A manifest for a set of files, for tooling and tests. Keys are the file names.
#[must_use]
pub fn manifest_for(files: &[(&str, &[u8])]) -> RuntimeManifest {
    RuntimeManifest {
        schema: MANIFEST_SCHEMA.to_owned(),
        files: files
            .iter()
            .map(|(name, bytes)| {
                (
                    (*name).to_owned(),
                    FileDigest {
                        size: bytes.len() as u64,
                        sha256: hivemind_model_catalog::sha256_hex(bytes),
                    },
                )
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hivemind_model_catalog::{BackendRequirements, DeviceClass, ModulePin, SwarmPin};
    use zip::write::{SimpleFileOptions, ZipWriter};

    const LIBRARY: &[u8] = b"module library bytes";
    const ENGINE: &[u8] = b"engine bytes";

    /// Builds a package zip with `entries` (name and bytes) and a manifest with `listed` files, and returns
    /// the path and a catalog entry that pins them.
    fn make_package(
        dir: &Path,
        entries: &[(&str, &[u8])],
        listed: &[(&str, &[u8])],
    ) -> (PathBuf, BackendEntry) {
        let manifest = manifest_for(listed);
        let manifest_bytes = serde_json::to_vec_pretty(&manifest).expect("manifest");
        let zip_path = dir.join("pkg.zip");
        let mut writer = ZipWriter::new(File::create(&zip_path).expect("create"));
        let options = SimpleFileOptions::default();
        writer.start_file(MANIFEST_ENTRY, options).expect("start");
        writer.write_all(&manifest_bytes).expect("write");
        for (name, bytes) in entries {
            writer.start_file(*name, options).expect("start");
            writer.write_all(bytes).expect("write");
        }
        writer.finish().expect("finish");
        let zip_bytes = fs::read(&zip_path).expect("read back");
        let backend = BackendEntry {
            backend_id: "test-cpu".to_owned(),
            display_name: "test".to_owned(),
            platform: "win-x64".to_owned(),
            accelerators: vec![DeviceClass::Cpu],
            priority: 1,
            requires: BackendRequirements {
                min_ram_bytes: 0,
                min_accelerator_bytes: 0,
            },
            module: ModulePin {
                abi_version: 1,
                engine: "llama.cpp".to_owned(),
                engine_version: "test".to_owned(),
                library_file: "module.dll".to_owned(),
                engine_file: "engine.exe".to_owned(),
            },
            package: PackagePin {
                file_name: "pkg.zip".to_owned(),
                size_bytes: zip_bytes.len() as u64,
                sha256: hivemind_model_catalog::sha256_hex(&zip_bytes),
                manifest_sha256: hivemind_model_catalog::sha256_hex(&manifest_bytes),
                swarm: SwarmPin {
                    metainfo_sha256: "0".repeat(64),
                    infohash: "1".repeat(40),
                    piece_length: 16 << 10,
                },
            },
        };
        (zip_path, backend)
    }

    fn good_listing() -> Vec<(&'static str, &'static [u8])> {
        vec![("module.dll", LIBRARY), ("engine.exe", ENGINE)]
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hm-package-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch");
        dir
    }

    #[test]
    fn a_listed_package_installs_and_verifies_again_later() {
        let dir = scratch("good");
        let (zip, backend) = make_package(&dir, &good_listing(), &good_listing());
        let store = dir.join("store");
        let installed = install_package(&store, &backend, &zip).expect("installs");
        assert_eq!(
            fs::read(installed.join("module.dll")).expect("module"),
            LIBRARY
        );
        assert_eq!(verified_install(&store, &backend), Some(installed));
    }

    #[cfg(unix)]
    #[test]
    fn the_installed_engine_is_executable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("exec");
        let mut listing = good_listing();
        listing.push(("layer-engine", &b"layers"[..]));
        let (zip, backend) = make_package(&dir, &listing, &listing);
        let installed = install_package(&dir.join("store"), &backend, &zip).expect("installs");
        for name in ["engine.exe", "layer-engine"] {
            let mode = fs::metadata(installed.join(name))
                .expect("engine")
                .permissions()
                .mode();
            assert_eq!(mode & 0o111, 0o111, "{name} must be executable");
        }
    }

    #[test]
    fn a_package_whose_bytes_do_not_match_the_catalog_is_refused() {
        let dir = scratch("digest");
        let (zip, mut backend) = make_package(&dir, &good_listing(), &good_listing());
        backend.package.sha256 = "2".repeat(64);
        assert!(matches!(
            install_package(&dir.join("store"), &backend, &zip),
            Err(PackageError::Mismatch(_))
        ));
    }

    #[test]
    fn a_file_the_manifest_does_not_list_is_refused_and_nothing_is_installed() {
        let dir = scratch("unlisted");
        let mut entries = good_listing();
        entries.push(("extra.dll", &b"not listed"[..]));
        let (zip, backend) = make_package(&dir, &entries, &good_listing());
        let store = dir.join("store");
        assert!(matches!(
            install_package(&store, &backend, &zip),
            Err(PackageError::Refused(reason)) if reason.contains("extra.dll")
        ));
        assert!(verified_install(&store, &backend).is_none());
        assert!(!install_dir(&store, &backend).exists());
    }

    #[test]
    fn a_listed_file_that_is_missing_from_the_package_is_refused() {
        let dir = scratch("missing");
        let (zip, backend) = make_package(&dir, &[("module.dll", LIBRARY)], &good_listing());
        assert!(matches!(
            install_package(&dir.join("store"), &backend, &zip),
            Err(PackageError::Refused(reason)) if reason.contains("engine.exe")
        ));
    }

    #[test]
    fn a_manifest_that_does_not_match_its_pin_is_refused() {
        let dir = scratch("pin");
        let (zip, mut backend) = make_package(&dir, &good_listing(), &good_listing());
        backend.package.manifest_sha256 = "3".repeat(64);
        // The package digest still matches, so the manifest pin is what refuses it.
        assert!(matches!(
            install_package(&dir.join("store"), &backend, &zip),
            Err(PackageError::Manifest(_))
        ));
    }

    #[test]
    fn the_module_and_the_engine_must_both_be_listed() {
        let dir = scratch("roles");
        let listing: Vec<(&str, &[u8])> = vec![("module.dll", LIBRARY)];
        let (zip, backend) = make_package(&dir, &listing, &listing);
        assert!(matches!(
            install_package(&dir.join("store"), &backend, &zip),
            Err(PackageError::Refused(reason)) if reason.contains("engine")
        ));
    }

    #[test]
    fn a_damaged_install_is_not_trusted_again() {
        let dir = scratch("damaged");
        let (zip, backend) = make_package(&dir, &good_listing(), &good_listing());
        let store = dir.join("store");
        let installed = install_package(&store, &backend, &zip).expect("installs");
        fs::write(installed.join("engine.exe"), b"tampered!!").expect("tamper");
        assert!(verified_install(&store, &backend).is_none());
    }
}
