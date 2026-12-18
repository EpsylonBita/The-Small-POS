//! Secure terminal config storage using the OS credential store.
//!
//! On Windows this uses DPAPI (via the `keyring` crate), on macOS Keychain,
//! and on Linux the Secret Service API. This replaces Electron's
//! `safeStorage` + flat-file approach.

use keyring::Entry;
use serde_json::Value;
use tracing::warn;
use zeroize::Zeroizing;

// Keyring service name. Production reads/writes `the-small-pos`. Tests
// that seed/clean credentials via `storage::set_credential` /
// `storage::delete_credential` (notably `credential_guard()` in
// `terminal_helpers::tests`) would otherwise overwrite and later wipe the
// operator's real onboarded credentials — every `cargo test` run would
// silently kick the live POS back into onboarding. Using a separate
// `the-small-pos-test` namespace under `#[cfg(test)]` isolates test
// state completely so production keyring entries survive any number of
// test runs.
#[cfg(all(not(test), not(all(debug_assertions, feature = "onboarding-preview"))))]
const DEFAULT_SERVICE_NAME: &str = "the-small-pos";
#[cfg(all(not(test), debug_assertions, feature = "onboarding-preview"))]
const DEFAULT_SERVICE_NAME: &str = "the-small-pos-onboarding-preview";
#[cfg(test)]
const DEFAULT_SERVICE_NAME: &str = "the-small-pos-test";

/// Debug builds only: a second till on the same PC (the local restaurant
/// simulation) names its own keyring namespace through
/// `THE_SMALL_POS_KEYRING_SERVICE`, which must start with `the-small-pos-sim`,
/// so it never reads or overwrites the credentials of the till installed on
/// that machine. Release builds and tests ignore the variable.
fn service_name() -> &'static str {
    #[cfg(all(debug_assertions, not(test), not(feature = "onboarding-preview")))]
    {
        static OVERRIDE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        if let Some(name) = OVERRIDE
            .get_or_init(|| {
                std::env::var("THE_SMALL_POS_KEYRING_SERVICE")
                    .ok()
                    .map(|value| value.trim().to_string())
                    .filter(|value| value.starts_with("the-small-pos-sim"))
            })
            .as_deref()
        {
            return name;
        }
    }
    DEFAULT_SERVICE_NAME
}

// Credential keys
const KEY_ADMIN_URL: &str = "admin_dashboard_url";
const KEY_TERMINAL_ID: &str = "terminal_id";
const KEY_API_KEY: &str = "pos_api_key";
const KEY_BRANCH_ID: &str = "branch_id";
const KEY_ORG_ID: &str = "organization_id";
const KEY_BUSINESS_TYPE: &str = "business_type";
const KEY_SUPABASE_URL: &str = "supabase_url";
const KEY_SUPABASE_ANON_KEY: &str = "supabase_anon_key";
const KEY_GHOST_MODE_FEATURE_ENABLED: &str = "ghost_mode_feature_enabled";
pub const KEY_REPAIR_QUEUE_AES_KEY_V1: &str = "repair_queue_aes_key_v1";
pub const KEY_REPAIR_SCOPE_V1: &str = "repair_scope_v1";
pub const KEY_REPAIR_ENTITLEMENT_V1: &str = "repair_entitlement_v1";
pub const KEY_REPAIR_ACTOR_ATTESTATION_V1: &str = "repair_actor_attestation_v1";
pub const KEY_REPAIR_SCOPE_TRANSITION_JOURNAL_V1: &str = "repair_scope_transition_journal_v1";
pub const KEY_CALLERID_SIP_PASSWORD: &str = "callerid_sip_password";
pub const KEY_CALLERID_ACTIVATION_CACHE_MANIFEST: &str = "callerid_activation_cache_manifest_v1";
pub const CALLERID_ACTIVATION_CACHE_BANK_A_KEYS: [&str; 8] = [
    "callerid_activation_cache_a0_v1",
    "callerid_activation_cache_a1_v1",
    "callerid_activation_cache_a2_v1",
    "callerid_activation_cache_a3_v1",
    "callerid_activation_cache_a4_v1",
    "callerid_activation_cache_a5_v1",
    "callerid_activation_cache_a6_v1",
    "callerid_activation_cache_a7_v1",
];
pub const CALLERID_ACTIVATION_CACHE_BANK_B_KEYS: [&str; 8] = [
    "callerid_activation_cache_b0_v1",
    "callerid_activation_cache_b1_v1",
    "callerid_activation_cache_b2_v1",
    "callerid_activation_cache_b3_v1",
    "callerid_activation_cache_b4_v1",
    "callerid_activation_cache_b5_v1",
    "callerid_activation_cache_b6_v1",
    "callerid_activation_cache_b7_v1",
];
/// The staff PIN hashes a main till checks an offline check-in against
/// (`staff_pin_vault.rs`): a manifest naming the live bank, and two banks of
/// chunks so a rewrite never corrupts the last good copy. Native only: the
/// renderer can neither read nor write them.
pub const KEY_STAFF_PIN_VAULT_MANIFEST: &str = "staff_pin_vault_manifest_v1";
pub const STAFF_PIN_VAULT_BANK_A_KEYS: [&str; 16] = [
    "staff_pin_vault_a0_v1",
    "staff_pin_vault_a1_v1",
    "staff_pin_vault_a2_v1",
    "staff_pin_vault_a3_v1",
    "staff_pin_vault_a4_v1",
    "staff_pin_vault_a5_v1",
    "staff_pin_vault_a6_v1",
    "staff_pin_vault_a7_v1",
    "staff_pin_vault_a8_v1",
    "staff_pin_vault_a9_v1",
    "staff_pin_vault_a10_v1",
    "staff_pin_vault_a11_v1",
    "staff_pin_vault_a12_v1",
    "staff_pin_vault_a13_v1",
    "staff_pin_vault_a14_v1",
    "staff_pin_vault_a15_v1",
];
pub const STAFF_PIN_VAULT_BANK_B_KEYS: [&str; 16] = [
    "staff_pin_vault_b0_v1",
    "staff_pin_vault_b1_v1",
    "staff_pin_vault_b2_v1",
    "staff_pin_vault_b3_v1",
    "staff_pin_vault_b4_v1",
    "staff_pin_vault_b5_v1",
    "staff_pin_vault_b6_v1",
    "staff_pin_vault_b7_v1",
    "staff_pin_vault_b8_v1",
    "staff_pin_vault_b9_v1",
    "staff_pin_vault_b10_v1",
    "staff_pin_vault_b11_v1",
    "staff_pin_vault_b12_v1",
    "staff_pin_vault_b13_v1",
    "staff_pin_vault_b14_v1",
    "staff_pin_vault_b15_v1",
];
/// Renderer-side authenticated session blob. Wave 1 C6 moved this out of
/// renderer-accessible `localStorage` because the stored object includes
/// `sessionId`, `staffId`, `branchId`, and `organizationId` — all of which
/// amount to live credentials. The OS keyring keeps the blob out of the
/// JavaScript heap except for the moment it is fetched over the IPC.
const KEY_POS_SESSION: &str = "pos_session";
const KEY_LAN_PAIRS_V1: &str = "cafe_lan_pairs_v1";

/// All credential keys managed by this module.
const ALL_KEYS: &[&str] = &[
    // Reset helpers must remove the durable repair barrier before generic
    // terminal identity keys; otherwise the identity-write interceptor would
    // correctly reject those deletes while reset_pending is latched.
    KEY_REPAIR_SCOPE_V1,
    KEY_REPAIR_QUEUE_AES_KEY_V1,
    KEY_REPAIR_ENTITLEMENT_V1,
    KEY_REPAIR_ACTOR_ATTESTATION_V1,
    KEY_REPAIR_SCOPE_TRANSITION_JOURNAL_V1,
    KEY_LAN_PAIRS_V1,
    KEY_ADMIN_URL,
    KEY_TERMINAL_ID,
    KEY_API_KEY,
    ROTATION_OLD,
    ROTATION_HASHES,
    KEY_BRANCH_ID,
    KEY_ORG_ID,
    KEY_BUSINESS_TYPE,
    KEY_SUPABASE_URL,
    KEY_SUPABASE_ANON_KEY,
    KEY_GHOST_MODE_FEATURE_ENABLED,
    KEY_CALLERID_SIP_PASSWORD,
    KEY_CALLERID_ACTIVATION_CACHE_MANIFEST,
    CALLERID_ACTIVATION_CACHE_BANK_A_KEYS[0],
    CALLERID_ACTIVATION_CACHE_BANK_A_KEYS[1],
    CALLERID_ACTIVATION_CACHE_BANK_A_KEYS[2],
    CALLERID_ACTIVATION_CACHE_BANK_A_KEYS[3],
    CALLERID_ACTIVATION_CACHE_BANK_A_KEYS[4],
    CALLERID_ACTIVATION_CACHE_BANK_A_KEYS[5],
    CALLERID_ACTIVATION_CACHE_BANK_A_KEYS[6],
    CALLERID_ACTIVATION_CACHE_BANK_A_KEYS[7],
    CALLERID_ACTIVATION_CACHE_BANK_B_KEYS[0],
    CALLERID_ACTIVATION_CACHE_BANK_B_KEYS[1],
    CALLERID_ACTIVATION_CACHE_BANK_B_KEYS[2],
    CALLERID_ACTIVATION_CACHE_BANK_B_KEYS[3],
    CALLERID_ACTIVATION_CACHE_BANK_B_KEYS[4],
    CALLERID_ACTIVATION_CACHE_BANK_B_KEYS[5],
    CALLERID_ACTIVATION_CACHE_BANK_B_KEYS[6],
    CALLERID_ACTIVATION_CACHE_BANK_B_KEYS[7],
    KEY_POS_SESSION,
    KEY_STAFF_PIN_VAULT_MANIFEST,
    STAFF_PIN_VAULT_BANK_A_KEYS[0],
    STAFF_PIN_VAULT_BANK_A_KEYS[1],
    STAFF_PIN_VAULT_BANK_A_KEYS[2],
    STAFF_PIN_VAULT_BANK_A_KEYS[3],
    STAFF_PIN_VAULT_BANK_A_KEYS[4],
    STAFF_PIN_VAULT_BANK_A_KEYS[5],
    STAFF_PIN_VAULT_BANK_A_KEYS[6],
    STAFF_PIN_VAULT_BANK_A_KEYS[7],
    STAFF_PIN_VAULT_BANK_A_KEYS[8],
    STAFF_PIN_VAULT_BANK_A_KEYS[9],
    STAFF_PIN_VAULT_BANK_A_KEYS[10],
    STAFF_PIN_VAULT_BANK_A_KEYS[11],
    STAFF_PIN_VAULT_BANK_A_KEYS[12],
    STAFF_PIN_VAULT_BANK_A_KEYS[13],
    STAFF_PIN_VAULT_BANK_A_KEYS[14],
    STAFF_PIN_VAULT_BANK_A_KEYS[15],
    STAFF_PIN_VAULT_BANK_B_KEYS[0],
    STAFF_PIN_VAULT_BANK_B_KEYS[1],
    STAFF_PIN_VAULT_BANK_B_KEYS[2],
    STAFF_PIN_VAULT_BANK_B_KEYS[3],
    STAFF_PIN_VAULT_BANK_B_KEYS[4],
    STAFF_PIN_VAULT_BANK_B_KEYS[5],
    STAFF_PIN_VAULT_BANK_B_KEYS[6],
    STAFF_PIN_VAULT_BANK_B_KEYS[7],
    STAFF_PIN_VAULT_BANK_B_KEYS[8],
    STAFF_PIN_VAULT_BANK_B_KEYS[9],
    STAFF_PIN_VAULT_BANK_B_KEYS[10],
    STAFF_PIN_VAULT_BANK_B_KEYS[11],
    STAFF_PIN_VAULT_BANK_B_KEYS[12],
    STAFF_PIN_VAULT_BANK_B_KEYS[13],
    STAFF_PIN_VAULT_BANK_B_KEYS[14],
    STAFF_PIN_VAULT_BANK_B_KEYS[15],
];

fn is_native_repair_private_key(key: &str) -> bool {
    matches!(
        key.trim().to_ascii_lowercase().as_str(),
        KEY_REPAIR_QUEUE_AES_KEY_V1
            | KEY_REPAIR_SCOPE_V1
            | KEY_REPAIR_ENTITLEMENT_V1
            | KEY_REPAIR_ACTOR_ATTESTATION_V1
            | KEY_REPAIR_SCOPE_TRANSITION_JOURNAL_V1
    )
}

fn is_native_repair_actor_key(key: &str) -> bool {
    key.trim()
        .eq_ignore_ascii_case(KEY_REPAIR_ACTOR_ATTESTATION_V1)
}

fn is_lan_pair_private_key(key: &str) -> bool {
    let normalized = key.trim().to_ascii_lowercase();
    normalized == KEY_LAN_PAIRS_V1 || normalized.starts_with("cafe_lan_pair_v1:")
}

/// The staff PIN hash vault's own keys: only `staff_pin_vault.rs` reads or
/// writes them, through the `staff_pin_vault_*` functions below.
pub(crate) fn is_staff_pin_vault_key(key: &str) -> bool {
    key.trim()
        .to_ascii_lowercase()
        .starts_with("staff_pin_vault_")
}

/// Hosted staff sessions recorded at a server check-in: only
/// `hosted_staff_sessions.rs` reads or writes them, through the
/// `hosted_staff_session_*` functions below. A session id is a header value
/// that acts for that person, so no generic settings read may return it.
pub(crate) fn is_hosted_staff_session_key(key: &str) -> bool {
    key.trim()
        .to_ascii_lowercase()
        .starts_with(crate::hosted_staff_sessions::KEY_PREFIX)
}

fn lan_pair_store_mutex() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    &LOCK
}

fn validate_lan_pair_key(key: &str) -> Result<(), String> {
    if !key.starts_with("cafe_lan_pair_v1:")
        || key.len() <= "cafe_lan_pair_v1:".len()
        || key.len() > 280
        || key.chars().any(char::is_control)
    {
        return Err("LAN_PAIR_CREDENTIAL_INVALID".into());
    }
    Ok(())
}

fn validate_lan_pair_record(key: &str, record: &Value) -> Result<(), String> {
    validate_lan_pair_key(key)?;
    let fields = record.as_object().ok_or("LAN_PAIR_CREDENTIAL_INVALID")?;
    let expected = [
        "organization_id",
        "branch_id",
        "parent_terminal_id",
        "source_terminal_id",
        "secret_hex",
    ];
    if fields.len() != expected.len() || expected.iter().any(|field| !fields.contains_key(*field)) {
        return Err("LAN_PAIR_CREDENTIAL_INVALID".to_string());
    }
    for field in &expected[..4] {
        let id = record[*field]
            .as_str()
            .ok_or("LAN_PAIR_CREDENTIAL_INVALID")?;
        if id.is_empty() || id.len() > 255 || id.chars().any(char::is_control) {
            return Err("LAN_PAIR_CREDENTIAL_INVALID".to_string());
        }
    }
    for field in ["organization_id", "branch_id"] {
        uuid::Uuid::parse_str(record[field].as_str().unwrap())
            .map_err(|_| "LAN_PAIR_CREDENTIAL_INVALID")?;
    }
    let source = record["source_terminal_id"].as_str().unwrap();
    if key != format!("cafe_lan_pair_v1:{source}") || key.len() > 280 {
        return Err("LAN_PAIR_CREDENTIAL_INVALID".to_string());
    }
    let secret = record["secret_hex"]
        .as_str()
        .ok_or("LAN_PAIR_CREDENTIAL_INVALID")?;
    if secret.len() != 64 || !secret.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("LAN_PAIR_CREDENTIAL_INVALID".to_string());
    }
    Ok(())
}

fn read_lan_pair_store() -> Result<serde_json::Map<String, Value>, String> {
    let Some(encoded) = get_credential_strict(KEY_LAN_PAIRS_V1)? else {
        return Ok(serde_json::Map::new());
    };
    if encoded.len() > 2048 {
        return Err("LAN_PAIR_STORE_INVALID".into());
    }
    let value: Value = serde_json::from_str(&encoded).map_err(|_| "LAN_PAIR_STORE_INVALID")?;
    let pairs = value.as_object().ok_or("LAN_PAIR_STORE_INVALID")?;
    if pairs.len() > 2 {
        return Err("LAN_PAIR_STORE_INVALID".into());
    }
    for (key, record) in pairs {
        validate_lan_pair_record(key, record).map_err(|_| "LAN_PAIR_STORE_INVALID")?;
    }
    Ok(pairs.clone())
}

fn write_lan_pair_store(pairs: &serde_json::Map<String, Value>) -> Result<(), String> {
    if pairs.is_empty() {
        delete_credential_uncoordinated(KEY_LAN_PAIRS_V1)?;
        if get_credential_strict(KEY_LAN_PAIRS_V1)?.is_some() {
            return Err("LAN_PAIR_STORE_VERIFY_FAILED".into());
        }
        return Ok(());
    }
    if pairs.len() > 2 {
        return Err("LAN_PAIR_CAPACITY_EXCEEDED".into());
    }
    let encoded =
        Zeroizing::new(serde_json::to_string(pairs).map_err(|_| "LAN_PAIR_STORE_INVALID")?);
    // One managed credential also fits Windows' credential blob bound and
    // ensures reset can remove every pair without an unreliable key index.
    if encoded.len() > 2048 {
        return Err("LAN_PAIR_CAPACITY_EXCEEDED".into());
    }
    set_credential_uncoordinated(KEY_LAN_PAIRS_V1, &encoded)?;
    if get_credential_strict(KEY_LAN_PAIRS_V1)?
        .as_deref()
        .map(String::as_str)
        != Some(encoded.as_str())
    {
        return Err("LAN_PAIR_STORE_VERIFY_FAILED".into());
    }
    Ok(())
}

pub(crate) fn get_lan_pair_record(key: &str) -> Result<Option<Zeroizing<String>>, String> {
    validate_lan_pair_key(key)?;
    read_lan_pair_store()?
        .get(key)
        .map(|record| {
            serde_json::to_string(record)
                .map(Zeroizing::new)
                .map_err(|_| "LAN_PAIR_STORE_INVALID".into())
        })
        .transpose()
}

pub(crate) fn set_lan_pair_record(key: &str, record_json: &str) -> Result<(), String> {
    let record: Value =
        serde_json::from_str(record_json).map_err(|_| "LAN_PAIR_CREDENTIAL_INVALID")?;
    validate_lan_pair_record(key, &record)?;
    let _guard = lan_pair_store_mutex()
        .lock()
        .map_err(|_| "LAN_PAIR_STORE_UNAVAILABLE")?;
    let mut pairs = read_lan_pair_store()?;
    pairs.insert(key.to_string(), record);
    write_lan_pair_store(&pairs)
}

pub(crate) fn delete_lan_pair_credential(key: &str) -> Result<(), String> {
    validate_lan_pair_key(key)?;
    let _guard = lan_pair_store_mutex()
        .lock()
        .map_err(|_| "LAN_PAIR_STORE_UNAVAILABLE")?;
    let mut pairs = read_lan_pair_store()?;
    pairs.remove(key);
    write_lan_pair_store(&pairs)
}

// ---------------------------------------------------------------------------
// Low-level helpers
// ---------------------------------------------------------------------------

/// Retrieve a single credential from the OS keyring. Returns `None` when the
/// entry does not exist (or the platform returns a "not found" error).
///
/// Under `#[cfg(test)]`, if a `tests::fake_keyring` is installed on the
/// current thread this delegates to the fake — tests that opt in get
/// hermetic, parallel-safe credential storage. Tests that do not install
/// a fake see the existing real-OS-keyring behaviour (namespaced to
/// `the-small-pos-test`).
pub fn get_credential(key: &str) -> Option<String> {
    if is_lan_pair_private_key(key)
        || is_staff_pin_vault_key(key)
        || is_hosted_staff_session_key(key)
        || is_rotation_slot(key)
    {
        return None;
    }
    match get_credential_strict(key) {
        Ok(value) => value.map(|value| value.to_string()),
        Err(error) => {
            warn!(key, error = %error, "keyring: failed to read credential");
            None
        }
    }
}

/// Strict keyring read used by native repair security state. Only an actual
/// `NoEntry` becomes `Ok(None)`; backend/entry errors remain distinguishable
/// so callers never rotate a key merely because the credential store failed.
pub(crate) fn get_credential_strict(key: &str) -> Result<Option<Zeroizing<String>>, String> {
    let value = read_credential_raw(key);
    if key == KEY_API_KEY {
        // Readers never wait on a switch. Until confirmation, either verified
        // key is usable; a failed/torn primary write falls back to the backup.
        if let Some(hashes) = rotation_marker() {
            if value
                .as_ref()
                .ok()
                .and_then(|v| v.as_ref())
                .is_some_and(|v| hashes.contains(&crate::support::key_rotation::hash(v)))
            {
                return value;
            }
            let old = read_credential_raw(ROTATION_OLD)?;
            if old
                .as_ref()
                .is_some_and(|v| hashes.first() == Some(&crate::support::key_rotation::hash(v)))
            {
                return Ok(old);
            }
            // A marker write can itself fail read-back before the primary
            // changes. Such metadata must not hide the still-current slot.
            return value;
        }
    }
    value
}

const ROTATION_OLD: &str = "pos_support_rotation_old";
const ROTATION_HASHES: &str = "pos_support_rotation_hashes";

/// The rotation hash marker as last read from the keyring, so a normal API-key
/// read costs one keyring read rather than two (keyring calls on hot paths are
/// the window-freeze class of 20/10). `marker` is `None` until read; every raw
/// write or delete of the marker, whichever path makes it (rotation, pairing,
/// reset), clears it and bumps `generation`, so a read that raced a write never
/// stores the stale answer. A new process starts unknown.
#[derive(Default)]
struct MarkerCache {
    generation: u64,
    marker: Option<Option<Vec<String>>>,
}
fn marker_cache() -> std::sync::Arc<std::sync::Mutex<MarkerCache>> {
    #[cfg(test)]
    if crate::tests::fake_keyring::is_installed() {
        thread_local! {
            static CACHE: std::sync::Arc<std::sync::Mutex<MarkerCache>> = Default::default();
        }
        return CACHE.with(Clone::clone);
    }
    static CACHE: std::sync::OnceLock<std::sync::Arc<std::sync::Mutex<MarkerCache>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default).clone()
}
fn rotation_marker() -> Option<Vec<String>> {
    let cache = marker_cache();
    let generation = {
        let cache = cache.lock().ok()?;
        if let Some(marker) = &cache.marker {
            return marker.clone();
        }
        cache.generation
    };
    let marker = match read_credential_raw(ROTATION_HASHES) {
        Ok(Some(raw)) => serde_json::from_str::<Vec<String>>(&raw)
            .ok()
            .filter(|hashes| hashes.len() == 2),
        Ok(None) => None,
        // A backend error is not an answer: read again next time.
        Err(_) => return None,
    };
    if let Ok(mut cache) = cache.lock() {
        if cache.generation == generation {
            cache.marker = Some(marker.clone());
        }
    }
    marker
}
fn invalidate_rotation_marker() {
    if let Ok(mut cache) = marker_cache().lock() {
        cache.generation = cache.generation.wrapping_add(1);
        cache.marker = None;
    }
}
#[cfg(test)]
pub(crate) fn rotation_marker_cached_for_test() -> Option<bool> {
    marker_cache()
        .lock()
        .ok()
        .and_then(|cache| cache.marker.as_ref().map(Option::is_some))
}
#[cfg(test)]
pub(crate) fn restart_rotation_marker_cache_for_test() {
    if let Ok(mut cache) = marker_cache().lock() {
        *cache = MarkerCache::default();
    }
}
fn is_rotation_slot(key: &str) -> bool {
    matches!(
        key.trim().to_ascii_lowercase().as_str(),
        ROTATION_OLD | ROTATION_HASHES
    )
}
fn api_key_write_lock() -> std::sync::Arc<std::sync::Mutex<()>> {
    #[cfg(test)]
    if crate::tests::fake_keyring::is_installed() {
        thread_local! {
            static LOCK: std::sync::Arc<std::sync::Mutex<()>> = Default::default();
        }
        return LOCK.with(Clone::clone);
    }
    static LOCK: std::sync::OnceLock<std::sync::Arc<std::sync::Mutex<()>>> =
        std::sync::OnceLock::new();
    LOCK.get_or_init(Default::default).clone()
}

fn read_credential_raw(key: &str) -> Result<Option<Zeroizing<String>>, String> {
    #[cfg(test)]
    if crate::tests::fake_keyring::is_installed() {
        return crate::tests::fake_keyring::get_strict(key).map(|value| value.map(Zeroizing::new));
    }

    let entry =
        Entry::new(service_name(), key).map_err(|_| "KEYRING_ENTRY_UNAVAILABLE".to_string())?;
    match entry.get_password() {
        Ok(password) => Ok(Some(Zeroizing::new(password))),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(_) => Err("KEYRING_READ_FAILED".to_string()),
    }
}

/// Native rotation receiver only. The backup is durable and verified before
/// the primary changes. Hash markers let concurrent readers reject a torn write.
pub(crate) fn install_rotated_api_key(
    old: &str,
    new: &str,
    permit: &crate::support::critical_op::SupportPermit,
) -> Result<(), String> {
    let lock = api_key_write_lock();
    let _switch = lock.try_lock().map_err(|_| "KEY_ROTATION_BUSY")?;
    let current = get_credential_strict(KEY_API_KEY)?.ok_or("KEY_ROTATION_READ_FAILED")?;
    if crate::support::key_rotation::hash(&current) != crate::support::key_rotation::hash(old) {
        return Err("KEY_ROTATION_CONFLICT".into());
    }
    if permit.is_cancelled() {
        return Err("KEY_ROTATION_DEFERRED".into());
    }
    set_credential_uncoordinated(ROTATION_OLD, old).map_err(|_| "KEY_ROTATION_WRITE_FAILED")?;
    if read_credential_raw(ROTATION_OLD)?
        .as_ref()
        .map(|v| crate::support::key_rotation::hash(v))
        != Some(crate::support::key_rotation::hash(old))
    {
        return Err("KEY_ROTATION_READ_FAILED".into());
    }
    if permit.is_cancelled() {
        return Err("KEY_ROTATION_DEFERRED".into());
    }
    let hashes = serde_json::json!([
        crate::support::key_rotation::hash(old),
        crate::support::key_rotation::hash(new)
    ])
    .to_string();
    set_credential_uncoordinated(ROTATION_HASHES, &hashes)
        .map_err(|_| "KEY_ROTATION_WRITE_FAILED")?;
    if read_credential_raw(ROTATION_HASHES)?
        .as_deref()
        .map(String::as_str)
        != Some(hashes.as_str())
    {
        return Err("KEY_ROTATION_READ_FAILED".into());
    }
    if permit.is_cancelled() {
        return Err("KEY_ROTATION_DEFERRED".into());
    }
    set_credential_raw(KEY_API_KEY, new).map_err(|_| "KEY_ROTATION_WRITE_FAILED")?;
    // Read the actual slot, not the fallback accessor, before ever confirming.
    if read_credential_raw(KEY_API_KEY)?
        .as_ref()
        .map(|v| crate::support::key_rotation::hash(v))
        != Some(crate::support::key_rotation::hash(new))
    {
        return Err("KEY_ROTATION_READ_FAILED".into());
    }
    Ok(())
}

pub(crate) fn rotation_alternate(presented: &str) -> Option<Zeroizing<String>> {
    let hashes = read_credential_raw(ROTATION_HASHES).ok()??;
    let hashes: Vec<String> = serde_json::from_str(&hashes).ok()?;
    if !hashes.contains(&crate::support::key_rotation::hash(presented)) {
        return None;
    }
    for slot in [KEY_API_KEY, ROTATION_OLD] {
        let Some(key) = read_credential_raw(slot).ok()? else {
            continue;
        };
        let hash = crate::support::key_rotation::hash(&key);
        if hashes.contains(&hash) && hash != crate::support::key_rotation::hash(presented) {
            return Some(key);
        }
    }
    None
}

pub(crate) fn finish_api_key_rotation(expected_hash: &str) -> Result<(), String> {
    let lock = api_key_write_lock();
    let _switch = lock.try_lock().map_err(|_| "KEY_ROTATION_BUSY")?;
    let current = read_credential_raw(KEY_API_KEY)?.ok_or("KEY_ROTATION_READ_FAILED")?;
    if crate::support::key_rotation::hash(&current) != expected_hash {
        return Err("KEY_ROTATION_CONFLICT".into());
    }
    // Keep non-secret hashes so a request dispatched with the old key just
    // before confirmation can retry with the current key after a 401. Normal
    // pairing/reset writes clear the marker under the same API-key lock.
    delete_credential_uncoordinated(ROTATION_OLD)
        .map_err(|_| "KEY_ROTATION_WRITE_FAILED".to_string())
}

/// Store a credential in the OS keyring.
///
/// Honours an installed `tests::fake_keyring` under `#[cfg(test)]`
/// (see [`get_credential`] for the rationale).
pub fn set_credential(key: &str, value: &str) -> Result<(), String> {
    if is_rotation_slot(key) {
        return Err("KEY_ROTATION_NATIVE_ONLY".into());
    }
    if is_lan_pair_private_key(key) {
        return Err("LAN_PAIR_NATIVE_ONLY".to_string());
    }
    if is_staff_pin_vault_key(key) {
        return Err("STAFF_PIN_VAULT_NATIVE_ONLY".to_string());
    }
    if is_hosted_staff_session_key(key) {
        return Err("HOSTED_STAFF_SESSION_NATIVE_ONLY".to_string());
    }
    if is_terminal_binding_key(key) {
        return Err("TERMINAL_CREDENTIAL_OWNER_REQUIRED".to_string());
    }
    if key
        .trim()
        .eq_ignore_ascii_case(KEY_REPAIR_SCOPE_TRANSITION_JOURNAL_V1)
    {
        return Err("REPAIR_TRANSITION_JOURNAL_NATIVE_ONLY".to_string());
    }
    if is_native_repair_actor_key(key) {
        return Err("REPAIR_ACTOR_ATTESTATION_NATIVE_ONLY".to_string());
    }
    crate::repairs::coordinated_identity_credential_write(key, Some(value), || {
        set_credential_uncoordinated(key, value)
    })
}

fn is_terminal_binding_key(key: &str) -> bool {
    matches!(
        key.trim().to_ascii_lowercase().as_str(),
        KEY_API_KEY | KEY_TERMINAL_ID | KEY_ADMIN_URL | KEY_ORG_ID | KEY_BRANCH_ID
    )
}

pub(crate) fn set_terminal_credential(
    _owner: &crate::commands::settings::TerminalCredentialOwner,
    key: &str,
    value: &str,
) -> Result<(), String> {
    if !is_terminal_binding_key(key) {
        return Err("TERMINAL_CREDENTIAL_KEY_REQUIRED".to_string());
    }
    crate::repairs::coordinated_identity_credential_write(key, Some(value), || {
        set_credential_uncoordinated(key, value)
    })
}

#[cfg(test)]
pub(crate) fn seed_terminal_credential_for_test(key: &str, value: &str) -> Result<(), String> {
    if !is_terminal_binding_key(key) {
        return Err("TERMINAL_CREDENTIAL_KEY_REQUIRED".to_string());
    }
    set_credential_uncoordinated(key, value)
}

/// Persist the server-issued repair actor from the strict native bootstrap
/// path. Keeping this seam crate-private prevents renderer-facing generic
/// settings commands from minting or replacing offline repair authority.
pub(crate) fn set_repair_actor_attestation(value: &str) -> Result<(), String> {
    set_credential_uncoordinated(KEY_REPAIR_ACTOR_ATTESTATION_V1, value)
}

pub(crate) fn read_repair_transition_journal() -> Result<Option<Zeroizing<String>>, String> {
    get_credential_strict(KEY_REPAIR_SCOPE_TRANSITION_JOURNAL_V1)
        .map_err(|_| "REPAIR_TRANSITION_JOURNAL_UNAVAILABLE".to_string())
}

pub(crate) fn write_repair_transition_journal(value: &str) -> Result<(), String> {
    set_credential_uncoordinated(KEY_REPAIR_SCOPE_TRANSITION_JOURNAL_V1, value)
        .map_err(|_| "REPAIR_TRANSITION_JOURNAL_WRITE_FAILED".to_string())?;
    let stored = get_credential_strict(KEY_REPAIR_SCOPE_TRANSITION_JOURNAL_V1)
        .map_err(|_| "REPAIR_TRANSITION_JOURNAL_WRITE_FAILED".to_string())?;
    if stored.as_ref().map(|stored| stored.as_str()) != Some(value) {
        return Err("REPAIR_TRANSITION_JOURNAL_WRITE_FAILED".to_string());
    }
    Ok(())
}

pub(crate) fn delete_repair_transition_journal() -> Result<(), String> {
    delete_credential_uncoordinated(KEY_REPAIR_SCOPE_TRANSITION_JOURNAL_V1)
        .map_err(|_| "REPAIR_TRANSITION_JOURNAL_DELETE_FAILED".to_string())?;
    if get_credential_strict(KEY_REPAIR_SCOPE_TRANSITION_JOURNAL_V1)
        .map_err(|_| "REPAIR_TRANSITION_JOURNAL_DELETE_FAILED".to_string())?
        .is_some()
    {
        return Err("REPAIR_TRANSITION_JOURNAL_DELETE_FAILED".to_string());
    }
    Ok(())
}

fn set_credential_uncoordinated(key: &str, value: &str) -> Result<(), String> {
    if key == KEY_API_KEY {
        let lock = api_key_write_lock();
        let _switch = lock.lock().map_err(|_| "KEY_ROTATION_BUSY")?;
        // A pairing/reset owner replacing the credential invalidates a prior
        // handover. It must never resurrect that handover's old key.
        delete_credential_raw(ROTATION_HASHES)?;
        delete_credential_raw(ROTATION_OLD)?;
        return set_credential_raw(key, value);
    }
    set_credential_raw(key, value)
}
fn set_credential_raw(key: &str, value: &str) -> Result<(), String> {
    let result = set_credential_raw_inner(key, value);
    if key == ROTATION_HASHES {
        invalidate_rotation_marker();
    }
    result
}
fn set_credential_raw_inner(key: &str, value: &str) -> Result<(), String> {
    #[cfg(test)]
    if crate::tests::fake_keyring::is_installed() {
        crate::tests::fake_keyring::set_checked(key, value)?;
        return Ok(());
    }

    let entry = Entry::new(service_name(), key).map_err(|e| e.to_string())?;
    entry.set_password(value).map_err(|e| e.to_string())?;
    Ok(())
}

/// Delete a credential from the OS keyring. Silently succeeds if the entry
/// does not exist.
///
/// Honours an installed `tests::fake_keyring` under `#[cfg(test)]`.
pub fn delete_credential(key: &str) -> Result<(), String> {
    if is_rotation_slot(key) {
        return Err("KEY_ROTATION_NATIVE_ONLY".into());
    }
    if is_lan_pair_private_key(key) {
        return Err("LAN_PAIR_NATIVE_ONLY".to_string());
    }
    if is_staff_pin_vault_key(key) {
        return Err("STAFF_PIN_VAULT_NATIVE_ONLY".to_string());
    }
    if is_hosted_staff_session_key(key) {
        return Err("HOSTED_STAFF_SESSION_NATIVE_ONLY".to_string());
    }
    if is_terminal_binding_key(key) {
        return Err("TERMINAL_CREDENTIAL_OWNER_REQUIRED".to_string());
    }
    if key
        .trim()
        .eq_ignore_ascii_case(KEY_REPAIR_SCOPE_TRANSITION_JOURNAL_V1)
    {
        return Err("REPAIR_TRANSITION_JOURNAL_NATIVE_ONLY".to_string());
    }
    if is_native_repair_actor_key(key) {
        return Err("REPAIR_ACTOR_ATTESTATION_NATIVE_ONLY".to_string());
    }
    crate::repairs::coordinated_identity_credential_write(key, None, || {
        delete_credential_uncoordinated(key)
    })
}

pub(crate) fn delete_terminal_credential(
    _owner: &crate::commands::settings::TerminalCredentialOwner,
    key: &str,
) -> Result<(), String> {
    if !is_terminal_binding_key(key) {
        return Err("TERMINAL_CREDENTIAL_KEY_REQUIRED".to_string());
    }
    crate::repairs::coordinated_identity_credential_write(key, None, || {
        delete_credential_uncoordinated(key)
    })
}

/// Native-only read of one staff PIN vault key. Only an actual missing entry
/// is `Ok(None)`, so a credential-store failure never reads as "no hashes".
pub(crate) fn staff_pin_vault_read(key: &str) -> Result<Option<Zeroizing<String>>, String> {
    if !is_staff_pin_vault_key(key) {
        return Err("STAFF_PIN_VAULT_KEY_REQUIRED".to_string());
    }
    get_credential_strict(key)
}

/// Native-only write of one staff PIN vault key.
pub(crate) fn staff_pin_vault_write(key: &str, value: &str) -> Result<(), String> {
    if !is_staff_pin_vault_key(key) {
        return Err("STAFF_PIN_VAULT_KEY_REQUIRED".to_string());
    }
    set_credential_uncoordinated(key, value)
}

/// Native-only delete of one staff PIN vault key (missing is success).
pub(crate) fn staff_pin_vault_delete(key: &str) -> Result<(), String> {
    if !is_staff_pin_vault_key(key) {
        return Err("STAFF_PIN_VAULT_KEY_REQUIRED".to_string());
    }
    delete_credential_uncoordinated(key)
}

/// Native-only read of one hosted staff session. Only an actual missing entry
/// is `Ok(None)`.
pub(crate) fn hosted_staff_session_read(key: &str) -> Result<Option<Zeroizing<String>>, String> {
    if !is_hosted_staff_session_key(key) {
        return Err("HOSTED_STAFF_SESSION_KEY_REQUIRED".to_string());
    }
    get_credential_strict(key)
}

/// Native-only write of one hosted staff session.
pub(crate) fn hosted_staff_session_write(key: &str, value: &str) -> Result<(), String> {
    if !is_hosted_staff_session_key(key) {
        return Err("HOSTED_STAFF_SESSION_KEY_REQUIRED".to_string());
    }
    set_credential_uncoordinated(key, value)
}

/// Native-only delete of one hosted staff session (missing is success).
pub(crate) fn hosted_staff_session_delete(key: &str) -> Result<(), String> {
    if !is_hosted_staff_session_key(key) {
        return Err("HOSTED_STAFF_SESSION_KEY_REQUIRED".to_string());
    }
    delete_credential_uncoordinated(key)
}

/// Remove the managed repair actor only from native authentication/lifecycle
/// code. Factory/emergency reset still owns the key through `managed_keys()`.
pub(crate) fn delete_repair_actor_attestation() -> Result<(), String> {
    delete_credential_uncoordinated(KEY_REPAIR_ACTOR_ATTESTATION_V1)
}

fn delete_credential_uncoordinated(key: &str) -> Result<(), String> {
    if key == KEY_API_KEY {
        let lock = api_key_write_lock();
        let _switch = lock.lock().map_err(|_| "KEY_ROTATION_BUSY")?;
        delete_credential_raw(ROTATION_HASHES)?;
        delete_credential_raw(ROTATION_OLD)?;
        return delete_credential_raw(key);
    }
    delete_credential_raw(key)
}
fn delete_credential_raw(key: &str) -> Result<(), String> {
    let result = delete_credential_raw_inner(key);
    if key == ROTATION_HASHES {
        invalidate_rotation_marker();
    }
    result
}
fn delete_credential_raw_inner(key: &str) -> Result<(), String> {
    #[cfg(test)]
    if crate::tests::fake_keyring::is_installed() {
        crate::tests::fake_keyring::delete_checked(key)?;
        return Ok(());
    }

    let entry = Entry::new(service_name(), key).map_err(|e| e.to_string())?;
    match entry.delete_credential() {
        Ok(()) => Ok(()),
        Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// Delete one exact reset-manifest credential after the reset helper has
/// passed its native authorization, immutable ownership and claim-once gates.
pub(crate) fn delete_managed_credential_for_reset(
    owner: &crate::reset::ResetCredentialOwner,
    key: &str,
) -> Result<(), String> {
    if !owner.authorizes(key) || !ALL_KEYS.contains(&key) {
        return Err("RESET_CREDENTIAL_KEY_NOT_AUTHORIZED".to_string());
    }
    delete_credential_uncoordinated(key)
        .map_err(|_| "RESET_CREDENTIAL_DELETE_FAILED".to_string())?;
    match get_credential_strict(key) {
        Ok(None) => Ok(()),
        Ok(Some(_)) | Err(_) => Err("RESET_CREDENTIAL_DELETE_VERIFY_FAILED".to_string()),
    }
}

/// Clear the complete native repair identity while the caller already owns
/// `RepairTransitionGuard`. This deliberately bypasses the public identity
/// coordinator, whose non-reentrant transition mutex is already held.
pub(crate) fn delete_repair_identity_uncoordinated() -> Result<(), String> {
    let keys = [KEY_ORG_ID, KEY_BRANCH_ID, KEY_TERMINAL_ID];
    let mut failed = false;
    for key in keys {
        failed |= delete_credential_uncoordinated(key).is_err();
    }
    for key in keys {
        match get_credential_strict(key) {
            Ok(None) => {}
            Ok(Some(_)) | Err(_) => failed = true,
        }
    }
    if failed {
        Err("REPAIR_IDENTITY_CLEAR_FAILED".to_string())
    } else {
        Ok(())
    }
}

/// Replace the three native repair scope identities while the repair lifecycle
/// coordinator already owns its non-reentrant transition mutex. Calling the
/// public `set_credential` functions here would attempt to acquire that mutex a
/// second time and deadlock. This seam is intentionally narrow and verifies a
/// complete read-back before returning.
#[derive(Clone, Debug)]
pub(crate) struct RepairIdentityCredentialSnapshot {
    values: [Option<String>; 3],
}

fn restore_identity_values_uncoordinated(values: &[Option<String>; 3]) -> Result<(), String> {
    let keys = [KEY_ORG_ID, KEY_BRANCH_ID, KEY_TERMINAL_ID];
    let mut write_failed = false;

    // Attempt every field even after one failure so compensation has the best
    // possible chance of restoring a coherent identity rather than stopping
    // with a deliberately mixed tenant scope.
    for (key, value) in keys.iter().zip(values.iter()) {
        let result = match value.as_deref() {
            Some(value) => set_credential_uncoordinated(key, value),
            None => delete_credential_uncoordinated(key),
        };
        write_failed |= result.is_err();
    }

    let readback = keys
        .iter()
        .map(|key| get_credential_strict(key).map(|value| value.map(|value| value.to_string())))
        .collect::<Result<Vec<_>, _>>()?;
    if write_failed || readback.as_slice() != values.as_slice() {
        return Err("REPAIR_IDENTITY_COMPENSATION_FAILED".to_string());
    }
    Ok(())
}

pub(crate) fn restore_repair_identity_uncoordinated(
    snapshot: &RepairIdentityCredentialSnapshot,
) -> Result<(), String> {
    restore_identity_values_uncoordinated(&snapshot.values)
}

pub(crate) fn replace_repair_identity_uncoordinated(
    organization_id: &str,
    branch_id: &str,
    terminal_id: &str,
) -> Result<RepairIdentityCredentialSnapshot, String> {
    let replacements = [
        (KEY_ORG_ID, organization_id),
        (KEY_BRANCH_ID, branch_id),
        (KEY_TERMINAL_ID, terminal_id),
    ];
    let previous = replacements
        .iter()
        .map(|(key, _)| {
            get_credential_strict(key).map(|value| value.map(|value| value.to_string()))
        })
        .collect::<Result<Vec<_>, _>>()?;

    let snapshot = RepairIdentityCredentialSnapshot {
        values: previous
            .try_into()
            .map_err(|_| "REPAIR_IDENTITY_READBACK_FAILED".to_string())?,
    };

    for (key, value) in replacements.iter() {
        if set_credential_uncoordinated(key, value).is_err() {
            if restore_identity_values_uncoordinated(&snapshot.values).is_err() {
                crate::repairs::latch_startup_binding_maintenance_failure();
                return Err("REPAIR_IDENTITY_COMPENSATION_FAILED".to_string());
            }
            return Err("REPAIR_IDENTITY_WRITE_FAILED".to_string());
        }
    }
    for (key, expected) in replacements.iter().copied() {
        let actual = match get_credential_strict(key) {
            Ok(value) => value,
            Err(_) => {
                if restore_identity_values_uncoordinated(&snapshot.values).is_err() {
                    crate::repairs::latch_startup_binding_maintenance_failure();
                    return Err("REPAIR_IDENTITY_COMPENSATION_FAILED".to_string());
                }
                return Err("REPAIR_IDENTITY_READBACK_FAILED".to_string());
            }
        };
        if actual.as_ref().map(|value| value.as_str()) != Some(expected) {
            if restore_identity_values_uncoordinated(&snapshot.values).is_err() {
                crate::repairs::latch_startup_binding_maintenance_failure();
                return Err("REPAIR_IDENTITY_COMPENSATION_FAILED".to_string());
            }
            return Err("REPAIR_IDENTITY_READBACK_FAILED".to_string());
        }
    }
    Ok(snapshot)
}

/// Returns `true` when the three mandatory credentials exist.
pub fn has_credential(key: &str) -> bool {
    get_credential(key).is_some()
}

// ---------------------------------------------------------------------------
// High-level API
// ---------------------------------------------------------------------------

/// The terminal is considered configured when admin URL, terminal ID, and API
/// key are all present in the credential store.
pub fn is_configured() -> bool {
    has_credential(KEY_ADMIN_URL) && has_credential(KEY_TERMINAL_ID) && has_credential(KEY_API_KEY)
}

/// Return all stored terminal config as a JSON value that matches the shape
/// the React frontend expects.
#[allow(dead_code)]
pub fn get_full_config() -> Value {
    serde_json::json!({
        "terminal_id":     get_credential(KEY_TERMINAL_ID),
        "branch_id":       get_credential(KEY_BRANCH_ID),
        "organization_id": get_credential(KEY_ORG_ID),
        "admin_dashboard_url": get_credential(KEY_ADMIN_URL),
        "admin_url":       get_credential(KEY_ADMIN_URL),
        "business_type":   get_credential(KEY_BUSINESS_TYPE).unwrap_or_else(|| "food".to_string()),
        "ghost_mode_feature_enabled": get_credential(KEY_GHOST_MODE_FEATURE_ENABLED),
    })
}

// Store terminal credentials received during onboarding.
// ---------------------------------------------------------------------------
// POS session blob (Wave 1 C6)
// ---------------------------------------------------------------------------

/// Retrieve the persisted authenticated session blob, if any.
///
/// The blob is opaque to Rust — the renderer serialised it as JSON before
/// storing. We intentionally do not parse or schema-check it here: that
/// would couple the Rust keyring wrapper to the renderer's session shape,
/// which changes independently (e.g. when new fields are added on the JS
/// side). The renderer revalidates the blob on boot via its normal
/// session-validation flow, so a malformed blob is merely discarded.
// Serialize session invalidation with late bootstrap publication. The counter
// also fences logout followed by signing back in to the same session blob.
static REPAIR_SESSION_GENERATION: std::sync::Mutex<u64> = std::sync::Mutex::new(0);
// Accessed only while the generation mutex is held. A failed keyring delete
// must not let the surviving blob become eligible again in this process.
static REPAIR_SESSION_INELIGIBLE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
thread_local! {
    // Fake keyrings model separate terminals on each test thread.
    static TEST_REPAIR_SESSION_INELIGIBLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static TEST_REPAIR_SESSION_GENERATION: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

// Repair simulation #141 (03/12/2026): the desktop login is a PIN for a pseudo
// user ("admin-user" / "staff-user") that never names a person, so Repairs, which
// acts for a real staff member, could never sign in on a desktop till. The repair
// actor is the staff member on shift on this till, with the hosted session the
// server issued at their check-in (`hosted_staff_sessions`). Accessed only while
// the generation mutex is held. Memory only: the hosted session itself is
// persisted, and the renderer publishes the shift actor again after a restart.
static REPAIR_SHIFT_SESSION: std::sync::Mutex<Option<Zeroizing<String>>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
thread_local! {
    static TEST_REPAIR_SHIFT_SESSION: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

fn repair_shift_session() -> Option<Zeroizing<String>> {
    #[cfg(test)]
    if crate::tests::fake_keyring::is_installed() {
        return TEST_REPAIR_SHIFT_SESSION.with(|value| value.borrow().clone().map(Zeroizing::new));
    }
    REPAIR_SHIFT_SESSION
        .lock()
        .ok()
        .and_then(|value| value.as_ref().map(|blob| Zeroizing::new(blob.to_string())))
}

fn replace_repair_shift_session(next: Option<&str>) {
    #[cfg(test)]
    if crate::tests::fake_keyring::is_installed() {
        TEST_REPAIR_SHIFT_SESSION.with(|value| *value.borrow_mut() = next.map(str::to_string));
        return;
    }
    if let Ok(mut value) = REPAIR_SHIFT_SESSION.lock() {
        *value = next.map(|blob| Zeroizing::new(blob.to_string()));
    }
}

/// The session repair traffic acts with: the published shift actor when there
/// is one, else the renderer's own persisted session.
fn effective_repair_session_strict() -> Result<Option<Zeroizing<String>>, String> {
    match repair_shift_session() {
        Some(shift) => Ok(Some(shift)),
        None => session_get_strict(),
    }
}

/// Publish the staff member on shift as the repair actor (#141). Same lock,
/// generation and actor invalidation as a renderer session change. Publishing
/// the same blob again changes nothing.
pub(crate) fn repair_shift_session_set(payload: &str) -> Result<(), String> {
    let mut generation = REPAIR_SESSION_GENERATION
        .lock()
        .map_err(|_| "REPAIR_SESSION_UNAVAILABLE".to_string())?;
    if repair_shift_session().as_deref().map(|blob| blob.as_str()) == Some(payload) {
        return Ok(());
    }
    advance_repair_session_generation(&mut generation)?;
    set_repair_session_ineligible(true);
    crate::repair_transport::invalidate_repair_actor_for_session_claim(payload)?;
    replace_repair_shift_session(Some(payload));
    set_repair_session_ineligible(false);
    Ok(())
}

/// Withdraw the shift actor (#141): at that person's check-out (`staff_id`), or
/// for anyone (`None`). Their repair authority goes with it.
pub(crate) fn repair_shift_session_clear(staff_id: Option<&str>) -> Result<(), String> {
    let mut generation = REPAIR_SESSION_GENERATION
        .lock()
        .map_err(|_| "REPAIR_SESSION_UNAVAILABLE".to_string())?;
    let Some(current) = repair_shift_session() else {
        return Ok(());
    };
    if let Some(staff_id) = staff_id {
        let published = serde_json::from_str::<Value>(&current)
            .ok()
            .and_then(|value| {
                value
                    .get("staffId")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            });
        if published.as_deref().map(str::trim) != Some(staff_id.trim()) {
            return Ok(());
        }
    }
    advance_repair_session_generation(&mut generation)?;
    set_repair_session_ineligible(true);
    replace_repair_shift_session(None);
    crate::repair_transport::clear_repair_actor_credential()?;
    set_repair_session_ineligible(false);
    Ok(())
}

fn repair_session_ineligible() -> bool {
    #[cfg(test)]
    if crate::tests::fake_keyring::is_installed() {
        return TEST_REPAIR_SESSION_INELIGIBLE.with(|value| value.get());
    }
    REPAIR_SESSION_INELIGIBLE.load(std::sync::atomic::Ordering::Relaxed)
}

fn set_repair_session_ineligible(ineligible: bool) {
    #[cfg(test)]
    if crate::tests::fake_keyring::is_installed() {
        TEST_REPAIR_SESSION_INELIGIBLE.with(|value| value.set(ineligible));
        return;
    }
    REPAIR_SESSION_INELIGIBLE.store(ineligible, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(test)]
pub(crate) fn reset_test_repair_session_eligibility() {
    TEST_REPAIR_SESSION_INELIGIBLE.with(|value| value.set(false));
    // A fresh fake keyring is a fresh terminal: no shift actor (#141).
    TEST_REPAIR_SHIFT_SESSION.with(|value| *value.borrow_mut() = None);
}

#[cfg(test)]
pub(crate) fn repair_session_publication_is_locked() -> bool {
    REPAIR_SESSION_GENERATION.try_lock().is_err()
}

fn repair_session_generation(generation: u64) -> u64 {
    #[cfg(test)]
    if crate::tests::fake_keyring::is_installed() {
        return TEST_REPAIR_SESSION_GENERATION.with(|value| value.get());
    }
    generation
}

fn advance_repair_session_generation(generation: &mut u64) -> Result<(), String> {
    let next = repair_session_generation(*generation)
        .checked_add(1)
        .ok_or_else(|| "REPAIR_SESSION_UNAVAILABLE".to_string())?;
    #[cfg(test)]
    if crate::tests::fake_keyring::is_installed() {
        TEST_REPAIR_SESSION_GENERATION.with(|value| value.set(next));
        return Ok(());
    }
    *generation = next;
    Ok(())
}

pub(crate) fn repair_session_snapshot() -> Result<(u64, Option<Zeroizing<String>>), String> {
    repair_session_snapshot_with_source().map(|(generation, session, _)| (generation, session))
}

/// Include whether the effective session was published from the shift roster.
pub(crate) fn repair_session_snapshot_with_source(
) -> Result<(u64, Option<Zeroizing<String>>, bool), String> {
    let guard = REPAIR_SESSION_GENERATION
        .lock()
        .map_err(|_| "REPAIR_SESSION_UNAVAILABLE".to_string())?;
    let generation = repair_session_generation(*guard);
    if repair_session_ineligible() {
        return Ok((generation, None, false));
    }
    if let Some(shift_session) = repair_shift_session() {
        return Ok((generation, Some(shift_session), true));
    }
    Ok((generation, session_get_strict()?, false))
}

#[cfg(test)]
pub(crate) fn invalidate_repair_session_generation() -> Result<(), String> {
    let mut generation = REPAIR_SESSION_GENERATION
        .lock()
        .map_err(|_| "REPAIR_SESSION_UNAVAILABLE".to_string())?;
    advance_repair_session_generation(&mut generation)?;
    Ok(())
}

pub(crate) fn with_current_repair_session<T>(
    expected_generation: u64,
    expected_session: Option<&str>,
    publish: impl FnOnce() -> Result<T, crate::repair_transport::RepairHookError>,
) -> Result<T, crate::repair_transport::RepairHookError> {
    use crate::repair_transport::RepairHookError;
    let generation = REPAIR_SESSION_GENERATION
        .lock()
        .map_err(|_| RepairHookError::sign_in("REPAIR_EXPIRED_SESSION"))?;
    let current = effective_repair_session_strict()
        .map_err(|_| RepairHookError::sign_in("REPAIR_EXPIRED_SESSION"))?;
    if repair_session_ineligible()
        || repair_session_generation(*generation) != expected_generation
        || current.as_deref().map(|v| v.as_str()) != expected_session
    {
        return Err(RepairHookError::sign_in("REPAIR_EXPIRED_SESSION"));
    }
    publish()
}

pub fn session_get() -> Option<String> {
    get_credential(KEY_POS_SESSION)
}

/// Strict native repair session read. A missing staff session is an ordinary
/// `Ok(None)` sign-in prerequisite; an unavailable OS credential backend is a
/// distinct fail-closed result and must never be downgraded to "signed out".
pub(crate) fn session_get_strict() -> Result<Option<Zeroizing<String>>, String> {
    get_credential_strict(KEY_POS_SESSION)
        .map_err(|_| "REPAIR_SESSION_KEYRING_UNAVAILABLE".to_string())
}

/// Persist the authenticated session blob. `payload` must be pre-serialised
/// by the caller (the renderer uses `JSON.stringify`).
pub fn session_set(payload: &str) -> Result<(), String> {
    let mut generation = REPAIR_SESSION_GENERATION
        .lock()
        .map_err(|_| "REPAIR_SESSION_UNAVAILABLE".to_string())?;
    advance_repair_session_generation(&mut generation)?;
    set_repair_session_ineligible(true);
    // A published shift actor (#141) stays the repair session across renderer
    // session writes (e.g. a login renewal), so its authority is judged against it.
    // Before one is published, as after a restart, a sign-in that names nobody
    // leaves the right of the person who is checked in here.
    let shift = repair_shift_session();
    let keep = shift.is_none()
        && names_no_person(payload)
        && crate::repair_transport::checked_in_repair_right_holder().is_some();
    if !keep {
        let claim = shift
            .as_deref()
            .map(|blob| blob.as_str())
            .unwrap_or(payload);
        crate::repair_transport::invalidate_repair_actor_for_session_claim(claim)?;
    }
    set_credential(KEY_POS_SESSION, payload)?;
    set_repair_session_ineligible(false);
    Ok(())
}

/// The till's PIN sign-in ("admin-user", "staff-user"), as against a person's.
fn names_no_person(session: &str) -> bool {
    serde_json::from_str::<Value>(session).is_ok_and(|value| {
        value
            .get("staffId")
            .and_then(Value::as_str)
            .is_some_and(|staff| uuid::Uuid::parse_str(staff.trim()).is_err())
    })
}

/// Clear the persisted session blob. Silently succeeds if no session is
/// stored (matches `delete_credential`'s no-op-on-missing semantics).
pub fn session_clear() -> Result<(), String> {
    end_session(|| false)
}

/// The stored sign-in did not outlive the last run of the till. Nobody signed
/// out: the right to work on repairs of `on_shift`, the person who is checked in
/// and on shift here, stays.
pub(crate) fn session_expire(on_shift: Option<&str>) -> Result<(), String> {
    end_session(|| {
        let holder = crate::repair_transport::checked_in_repair_right_holder()
            .map(|session| session.staff_id);
        holder.is_some() && holder.as_deref() == on_shift
    })
}

fn end_session(keep_repair_right: impl FnOnce() -> bool) -> Result<(), String> {
    let mut generation = REPAIR_SESSION_GENERATION
        .lock()
        .map_err(|_| "REPAIR_SESSION_UNAVAILABLE".to_string())?;
    advance_repair_session_generation(&mut generation)?;
    set_repair_session_ineligible(true);
    // Signing out of the till also withdraws the shift actor (#141).
    replace_repair_shift_session(None);
    let session = delete_credential(KEY_POS_SESSION);
    let actor = if keep_repair_right() {
        Ok(())
    } else {
        crate::repair_transport::clear_repair_actor_credential()
    };
    // Filesystem cleanup cannot publish authority. Release the session lock
    // before cleanup; lifecycle callers may already own the transition lock.
    drop(generation);
    let cache = crate::repair_attachment_cache::purge_all();
    actor?;
    session?;
    cache
}

/// Invalidate both legacy renderer session state and native repair authority.
/// Both deletes are attempted so a retry can converge even after one backend
/// operation fails; any failure keeps the lifecycle marker fail-closed.
pub(crate) fn invalidate_terminal_authority() -> Result<(), String> {
    session_clear()
}

#[allow(dead_code)]
/// Delete every stored credential (factory reset).
///
/// The generic surface is deliberately fail-closed. Only the reset helper's
/// manifest-bound `ResetCredentialOwner` may delete the complete managed set.
pub fn factory_reset() -> Result<Value, String> {
    Err("TERMINAL_CREDENTIAL_OWNER_REQUIRED".to_string())
}

/// Returns the full set of credential keys managed by this module.
pub fn managed_keys() -> &'static [&'static str] {
    ALL_KEYS
}

/// Read a single terminal config value by key name.
///
/// The `category` parameter is accepted for compatibility with the existing
/// `terminal_config_get_setting(category, key)` stub but is currently unused.
pub fn get_setting(category: Option<&str>, key: Option<&str>) -> Value {
    match key {
        Some(k)
            if is_native_repair_private_key(k)
                || crate::is_sensitive_setting_path(category.unwrap_or("terminal"), k) =>
        {
            Value::Null
        }
        Some(k) => match get_credential(k) {
            Some(v) => Value::String(v),
            None => Value::Null,
        },
        None => Value::Null,
    }
}

/// Generic settings getter. For now we read from the credential store; once
/// the SQLite database (M4) is available, `settings_get` / `settings_get_local`
/// will read from the `local_settings` table instead.
pub fn settings_get(key: Option<&str>) -> Value {
    match key {
        Some(k)
            if is_native_repair_private_key(k)
                || crate::is_sensitive_setting_path("general", k) =>
        {
            Value::Null
        }
        Some(k) => match get_credential(k) {
            Some(v) => Value::String(v),
            None => Value::Null,
        },
        None => Value::Null,
    }
}

#[cfg(test)]
mod lan_pair_credential_tests {
    use super::*;

    fn record(child: &str) -> String {
        serde_json::json!({
            "organization_id":"00000000-0000-4000-8000-000000000001",
            "branch_id":"00000000-0000-4000-8000-000000000002",
            "parent_terminal_id":"main-a",
            "source_terminal_id":child,
            "secret_hex":"ab".repeat(32)
        })
        .to_string()
    }

    #[test]
    fn lan_pair_secrets_are_native_only() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        let key = "cafe_lan_pair_v1:waiter-a";
        let secret = record("waiter-a");
        set_lan_pair_record(key, &secret).unwrap();
        assert_eq!(
            get_lan_pair_record(key)
                .unwrap()
                .as_deref()
                .map(String::as_str),
            Some(secret.as_str())
        );
        // No unindexed per-child credential remains after pairing.
        assert!(get_credential_strict(key).unwrap().is_none());
        for private in [key, KEY_LAN_PAIRS_V1] {
            assert!(get_credential(private).is_none());
            assert!(get_setting(Some("terminal"), Some(private)).is_null());
            assert!(settings_get(Some(private)).is_null());
            assert_eq!(
                set_credential(private, &secret),
                Err("LAN_PAIR_NATIVE_ONLY".to_string())
            );
            assert_eq!(
                delete_credential(private),
                Err("LAN_PAIR_NATIVE_ONLY".to_string())
            );
        }
        delete_lan_pair_credential(key).unwrap();
        assert!(get_lan_pair_record(key).unwrap().is_none());
        assert!(get_credential_strict(KEY_LAN_PAIRS_V1).unwrap().is_none());
        assert!(set_lan_pair_record("api_key", &secret).is_err());
    }

    #[test]
    fn pair_capacity_rotation_revocation_and_reset_are_durable() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        for child in ["waiter-a", "waiter-b"] {
            set_lan_pair_record(&format!("cafe_lan_pair_v1:{child}"), &record(child)).unwrap();
        }
        assert_eq!(
            set_lan_pair_record("cafe_lan_pair_v1:waiter-c", &record("waiter-c")),
            Err("LAN_PAIR_CAPACITY_EXCEEDED".into())
        );
        let rotated = record("waiter-a").replace(&"ab".repeat(32), &"cd".repeat(32));
        set_lan_pair_record("cafe_lan_pair_v1:waiter-a", &rotated).unwrap();
        assert_eq!(
            get_lan_pair_record("cafe_lan_pair_v1:waiter-a")
                .unwrap()
                .as_deref()
                .map(String::as_str),
            Some(rotated.as_str())
        );
        delete_lan_pair_credential("cafe_lan_pair_v1:waiter-a").unwrap();
        assert!(get_lan_pair_record("cafe_lan_pair_v1:waiter-b")
            .unwrap()
            .is_some());
        crate::reset::factory_reset_with_authorized_owner_for_test().unwrap();
        assert!(get_lan_pair_record("cafe_lan_pair_v1:waiter-b")
            .unwrap()
            .is_none());
    }

    #[test]
    fn corrupt_pair_map_cannot_rotate_but_reset_still_removes_it() {
        let _keyring = crate::tests::fake_keyring::install_empty();
        set_credential_uncoordinated(KEY_LAN_PAIRS_V1, "corrupt").unwrap();
        assert!(get_lan_pair_record("cafe_lan_pair_v1:waiter-a").is_err());
        assert!(set_lan_pair_record("cafe_lan_pair_v1:waiter-a", &record("waiter-a")).is_err());
        crate::reset::factory_reset_with_authorized_owner_for_test().unwrap();
        assert!(get_credential_strict(KEY_LAN_PAIRS_V1).unwrap().is_none());
    }
}
