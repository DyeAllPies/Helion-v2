//! Regression guard: the coordinator binary still wires audit root signing.
//!
//! A static scan for the naming forms below, not a proof that no other form
//! would do. It lives here so it runs without building the coordinator.

const MAIN_RS: &str = include_str!("../../helion-coordinator/src/main.rs");

/// The source with comment lines and all whitespace removed, so indentation
/// and line endings do not matter.
fn code() -> String {
    MAIN_RS
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .flat_map(str::chars)
        .filter(|c| !c.is_whitespace())
        .collect()
}

fn assert_wired(form: &str) {
    assert!(code().contains(form), "coordinator main.rs lacks `{form}`");
}

#[test]
fn audit_signing_key_is_loaded_from_the_auth_store() {
    // The level is part of the form: a fixed one would ignore `HELION_PQC_DSA`.
    assert_wired("AuditSigner::load_or_create(&auth_store,secret_ring.as_deref(),pqc_params.dsa,)");
}

#[test]
fn audit_logger_is_given_the_signer() {
    assert_wired(".with_signer(audit_signer.clone())");
}

#[test]
fn daily_root_loop_is_started() {
    assert_wired("run_daily_root_loop(&daily_root_audit,");
}
