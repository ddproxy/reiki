use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use sha2::{Digest, Sha256};
use wasmtime::component::Component;
use wasmtime::{Config as WasmConfig, Engine};

use crate::capability::{
    Capability, DerivedCapabilities, capability_for_import, is_allowed_inert_import,
    is_allowed_non_capability_import, is_forbidden_wasi_interface,
};
use crate::config::{EffectiveLimits, WasmPluginConfig};
use crate::manifest::{EmbeddedManifest, HostCeilings, extract_embedded_manifest};

/// Interval between global epoch ticks. Stores set their own deadline in ticks,
/// so each call is bounded by its configured budget rather than by this constant.
pub(crate) const EPOCH_TICK_MS: u64 = 10;
const EPOCH_TICK: Duration = Duration::from_millis(EPOCH_TICK_MS);
/// Components are pinned by hash, but an unbounded read is still a denial of
/// service before the hash is checked. Keep the load-time allocation bounded.
pub const MAX_COMPONENT_BYTES: usize = 32 * 1024 * 1024;

#[cfg(unix)]
fn reject_world_writable(path: &Path) -> Result<(), String> {
    let mut current: PathBuf = path.to_path_buf();
    let mut is_file = true;
    loop {
        let meta = std::fs::metadata(&current)
            .map_err(|e| format!("cannot stat {}: {e}", current.display()))?;
        let mode = meta.permissions().mode();
        // A sticky world-writable parent (e.g. /tmp) does not let another user
        // replace this file; the file itself must never be world-writable.
        if mode & 0o002 != 0 && (is_file || mode & 0o1000 == 0) {
            return Err(format!("{} is world-writable", current.display()));
        }
        if !current.pop() {
            return Ok(());
        }
        is_file = false;
    }
}

#[cfg(not(unix))]
fn reject_world_writable(_path: &Path) -> Result<(), String> {
    Ok(())
}

/// Compiled Wasm engine shared across plugins.
pub struct WasmEngine {
    engine: Arc<Engine>,
    ceilings: HostCeilings,
}

impl WasmEngine {
    pub fn new() -> Result<Self, String> {
        Self::with_ceilings(HostCeilings::default())
    }

    pub fn with_ceilings(ceilings: HostCeilings) -> Result<Self, String> {
        let mut cfg = WasmConfig::new();
        cfg.wasm_component_model(true);
        cfg.consume_fuel(true);
        cfg.epoch_interruption(true);
        // No on-disk cache in v1 (P25); cache feature not enabled.
        // No debug info needed in production; keep deterministic.
        cfg.debug_info(false);
        let engine = Arc::new(Engine::new(&cfg).map_err(|e| format!("wasmtime engine: {e}"))?);
        let weak = Arc::downgrade(&engine);
        thread::Builder::new()
            .name("wasm-epoch".to_owned())
            .spawn(move || {
                loop {
                    thread::sleep(EPOCH_TICK);
                    let Some(engine) = weak.upgrade() else {
                        break;
                    };
                    engine.increment_epoch();
                    drop(engine);
                }
            })
            .map_err(|e| format!("wasmtime epoch ticker: {e}"))?;
        Ok(Self { engine, ceilings })
    }

    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    pub fn ceilings(&self) -> HostCeilings {
        self.ceilings
    }

    pub fn load_component(&self, config: &WasmPluginConfig) -> Result<LoadedComponent, String> {
        let bytes = self.read_component(config)?;
        self.load_component_bytes(config, &bytes)
    }

    /// Read a pinned component from a safe path. The path is canonicalised, must
    /// name a regular file, and neither the file nor any parent may be
    /// world-writable. The size is bounded before the bytes are read.
    pub fn read_component(&self, config: &WasmPluginConfig) -> Result<Vec<u8>, String> {
        let path = config
            .wasm
            .canonicalize()
            .map_err(|e| format!("cannot canonicalize {}: {e}", config.wasm.display()))?;
        let meta =
            std::fs::metadata(&path).map_err(|e| format!("cannot stat {}: {e}", path.display()))?;
        if !meta.is_file() {
            return Err(format!("{} is not a regular file", path.display()));
        }
        if meta.len() > MAX_COMPONENT_BYTES as u64 {
            return Err(format!(
                "component {} exceeds {} bytes",
                path.display(),
                MAX_COMPONENT_BYTES
            ));
        }
        reject_world_writable(&path)?;
        let bytes =
            std::fs::read(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        if bytes.len() > MAX_COMPONENT_BYTES {
            return Err(format!(
                "component {} exceeds {} bytes",
                path.display(),
                MAX_COMPONENT_BYTES
            ));
        }
        Ok(bytes)
    }

    /// Re-read and re-verify the pinned bytes without compiling or instantiating.
    /// Reload uses this before it keeps a running instance.
    pub fn verify_component_file(&self, config: &WasmPluginConfig) -> Result<(), String> {
        let bytes = self.read_component(config)?;
        let actual = sha256_hex(&bytes);
        if actual != config.sha256 {
            return Err(format!(
                "sha256 mismatch for {}: expected {}, got {actual}",
                config.wasm.display(),
                config.sha256
            ));
        }
        Ok(())
    }

    /// Effective limits for a pinned component, resolved from its manifest and
    /// operator overrides without compiling it.
    pub fn effective_limits(&self, config: &WasmPluginConfig) -> Result<EffectiveLimits, String> {
        let bytes = self.read_component(config)?;
        let actual = sha256_hex(&bytes);
        if actual != config.sha256 {
            return Err(format!(
                "sha256 mismatch for {}: expected {}, got {actual}",
                config.wasm.display(),
                config.sha256
            ));
        }
        let embedded = extract_embedded_manifest(&bytes)?;
        config
            .limits
            .resolve(&embedded.manifest.limits, &self.ceilings)
    }

    pub fn load_component_bytes(
        &self,
        config: &WasmPluginConfig,
        bytes: &[u8],
    ) -> Result<LoadedComponent, String> {
        let actual = sha256_hex(bytes);
        if actual != config.sha256 {
            return Err(format!(
                "sha256 mismatch for {}: expected {}, got {actual}",
                config.wasm.display(),
                config.sha256
            ));
        }
        let embedded = extract_embedded_manifest(bytes)?;
        if embedded.manifest.plugin.name != config.name {
            return Err(format!(
                "manifest name `{}` does not match configured plugin name `{}`",
                embedded.manifest.plugin.name, config.name
            ));
        }
        let component = Component::new(&self.engine, bytes)
            .map_err(|e| format!("cannot compile component {}: {e}", config.wasm.display()))?;
        let derived = derive_capabilities(&self.engine, &component)?;
        validate_imports(&self.engine, &component)?;
        validate_manifest_matches_imports(&embedded.manifest, &derived)?;
        validate_grants_cover_requests(&config.grants, &derived)?;
        validate_read_xor_egress(&config.grants, &derived)?;
        validate_role(config, &embedded.manifest)?;
        let limits = config
            .limits
            .resolve(&embedded.manifest.limits, &self.ceilings)?;
        Ok(LoadedComponent {
            component,
            embedded,
            derived,
            limits,
            config: config.clone(),
            bytes_sha256: actual,
        })
    }
}

pub struct LoadedComponent {
    pub component: Component,
    pub embedded: EmbeddedManifest,
    pub derived: DerivedCapabilities,
    pub limits: EffectiveLimits,
    pub config: WasmPluginConfig,
    pub bytes_sha256: String,
}

impl LoadedComponent {
    pub fn manifest(&self) -> &crate::manifest::Manifest {
        &self.embedded.manifest
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    let digest = h.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

pub fn sha256_hex_public(bytes: &[u8]) -> String {
    sha256_hex(bytes)
}

fn derive_capabilities(
    engine: &Engine,
    component: &Component,
) -> Result<DerivedCapabilities, String> {
    let ty = component.component_type();
    let mut caps = BTreeSet::new();
    for (name, _item) in ty.imports(engine) {
        if let Some(cap) = capability_for_import(name) {
            caps.insert(cap);
        }
    }
    Ok(DerivedCapabilities::new(caps))
}

pub fn derive_capabilities_public(
    engine: &Engine,
    component: &Component,
) -> Result<DerivedCapabilities, String> {
    derive_capabilities(engine, component)
}

fn validate_imports(engine: &Engine, component: &Component) -> Result<(), String> {
    let ty = component.component_type();
    let mut forbidden = BTreeSet::new();
    for (name, _item) in ty.imports(engine) {
        if is_forbidden_wasi_interface(name) {
            forbidden.insert(name.to_owned());
            continue;
        }
        if capability_for_import(name).is_some()
            || is_allowed_non_capability_import(name)
            || is_allowed_inert_import(name)
        {
            continue;
        }
        return Err(format!(
            "component imports unknown or unsupported interface `{name}`"
        ));
    }
    if !forbidden.is_empty() {
        return Err(format!(
            "component imports disallowed interface(s): {}",
            forbidden.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    Ok(())
}

pub fn validate_imports_public(engine: &Engine, component: &Component) -> Result<(), String> {
    validate_imports(engine, component)
}

fn validate_manifest_matches_imports(
    manifest: &crate::manifest::Manifest,
    derived: &DerivedCapabilities,
) -> Result<(), String> {
    let declared = manifest.declared_capabilities();
    for cap in derived.iter() {
        if cap.default_allowed() {
            continue;
        }
        if !declared.contains(&cap) {
            return Err(format!(
                "component imports capability `{}` but manifest does not declare it",
                cap.as_str()
            ));
        }
    }
    for cap in &declared {
        if cap.default_allowed() {
            continue;
        }
        if !derived.contains(*cap) {
            return Err(format!(
                "manifest declares `{}` but component does not import it",
                cap.as_str()
            ));
        }
    }
    Ok(())
}

pub fn validate_manifest_matches_imports_public(
    manifest: &crate::manifest::Manifest,
    derived: &DerivedCapabilities,
) -> Result<(), String> {
    validate_manifest_matches_imports(manifest, derived)
}

fn validate_grants_cover_requests(
    grants: &BTreeSet<Capability>,
    derived: &DerivedCapabilities,
) -> Result<(), String> {
    for cap in derived.iter() {
        if cap.default_allowed() {
            continue;
        }
        if !grants.contains(&cap) {
            return Err(format!(
                "plugin requests capability `{}` but config does not grant it",
                cap.as_str()
            ));
        }
    }
    // Also reject grants for capabilities not requested? Task says "plugin requesting more than config grants fails to load" - that's covered.
    // Extra grants in config are harmless but confusing; reject for clarity.
    for cap in grants {
        if !derived.contains(*cap) {
            return Err(format!(
                "config grants `{}` but component does not request it",
                cap.as_str()
            ));
        }
    }
    Ok(())
}

fn validate_read_xor_egress(
    grants: &BTreeSet<Capability>,
    derived: &DerivedCapabilities,
) -> Result<(), String> {
    if read_xor_egress_violation(grants, derived) {
        return Err(
            "read-xor-egress: plugin cannot hold data-read and egress capabilities".to_owned(),
        );
    }
    Ok(())
}

fn read_xor_egress_violation(grants: &BTreeSet<Capability>, derived: &DerivedCapabilities) -> bool {
    let has_read =
        derived.iter().any(|c| c.is_data_read()) || grants.iter().any(|c| c.is_data_read());
    let has_egress = derived.iter().any(|c| c.is_egress()) || grants.iter().any(|c| c.is_egress());
    has_read && has_egress
}

fn validate_role(
    config: &WasmPluginConfig,
    manifest: &crate::manifest::Manifest,
) -> Result<(), String> {
    if config.role == Some(crate::config::Role::Security)
        && config.on_error.as_deref() != Some("reject")
    {
        return Err("role = \"security\" requires on_error = \"reject\"".to_owned());
    }
    // manifest suggested-role is informational.
    let _ = manifest;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    use super::{MAX_COMPONENT_BYTES, WasmEngine, sha256_hex};
    use crate::config::{WasmPluginConfig, parse_wasm_plugin_config};

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(tag: &str) -> Self {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!("reiki-wasm-path-{tag}-{stamp}"));
            fs::create_dir(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn config(path: &Path, bytes: &[u8]) -> WasmPluginConfig {
        let mut table = toml::Table::new();
        table.insert(
            "wasm".to_owned(),
            toml::Value::String(path.display().to_string()),
        );
        table.insert("sha256".to_owned(), toml::Value::String(sha256_hex(bytes)));
        parse_wasm_plugin_config("fixture", &table).unwrap()
    }

    #[test]
    fn component_size_is_bounded() {
        assert_eq!(MAX_COMPONENT_BYTES, 32 * 1024 * 1024);
    }

    #[test]
    fn a_regular_file_and_a_symlink_to_it_can_be_read() {
        let engine = WasmEngine::new().unwrap();
        let root = TempRoot::new("regular");
        let file = root.path().join("plugin.wasm");
        let bytes = b"component bytes";
        fs::write(&file, bytes).unwrap();
        let link = root.path().join("link.wasm");
        std::os::unix::fs::symlink(&file, &link).unwrap();

        assert_eq!(engine.read_component(&config(&file, bytes)).unwrap(), bytes);
        assert_eq!(engine.read_component(&config(&link, bytes)).unwrap(), bytes);
    }

    #[test]
    fn directories_and_symlinks_to_them_are_refused() {
        let engine = WasmEngine::new().unwrap();
        let root = TempRoot::new("directory");
        let dir = root.path().join("plugin.wasm");
        fs::create_dir(&dir).unwrap();
        let link = root.path().join("link.wasm");
        std::os::unix::fs::symlink(&dir, &link).unwrap();

        let err = engine.read_component(&config(&dir, b"x")).unwrap_err();
        assert!(err.contains("not a regular file"), "{err}");
        let err = engine.read_component(&config(&link, b"x")).unwrap_err();
        assert!(err.contains("not a regular file"), "{err}");
    }

    #[test]
    fn world_writable_files_are_refused() {
        let engine = WasmEngine::new().unwrap();
        let root = TempRoot::new("file");
        let file = root.path().join("plugin.wasm");
        let bytes = b"component bytes";
        fs::write(&file, bytes).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o666)).unwrap();

        let err = engine.read_component(&config(&file, bytes)).unwrap_err();
        assert!(err.contains("world-writable"), "{err}");
    }

    #[test]
    fn world_writable_non_sticky_parents_are_refused() {
        let engine = WasmEngine::new().unwrap();
        let root = TempRoot::new("parent");
        let dir = root.path().join("plugins");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).unwrap();
        let file = dir.join("plugin.wasm");
        let bytes = b"component bytes";
        fs::write(&file, bytes).unwrap();

        let err = engine.read_component(&config(&file, bytes)).unwrap_err();
        assert!(err.contains("world-writable"), "{err}");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
}
