use std::process::Command;

#[test]
fn retired_adapter_commands_are_rejected_before_startup() {
    for command in [
        "--dispatch-goldbach",
        "--sync-goldbach",
        "--reconcile-upload",
        "--replay-events",
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_pm-host"))
            .env_clear()
            .arg(command)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            stderr.contains("unknown argument") && stderr.contains(command),
            "{stderr}"
        );
    }
}
