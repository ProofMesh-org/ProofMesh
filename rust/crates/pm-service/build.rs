fn main() {
    // Only the disposable two-service runner provisions this test. Cargo's
    // --all-features must remain usable without a database or a worker.
    println!("cargo::rustc-check-cfg=cfg(closure_e2e)");
    println!("cargo::rerun-if-env-changed=PM_TEST_CLOSURE_E2E");
    if std::env::var("PM_TEST_CLOSURE_E2E").as_deref() == Ok("1") {
        println!("cargo::rustc-cfg=closure_e2e");
    }
}
