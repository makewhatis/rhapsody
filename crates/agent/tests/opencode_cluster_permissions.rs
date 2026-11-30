//! Behavioral gate against the pinned CLI, with fake credentials only.
use std::process::Command;

#[test]
#[ignore = "requires installed OpenCode 1.18.30; run explicitly when changing cluster permissions"]
fn native_reads_deny_operator_credentials_but_allow_agent_file() {
    let version = Command::new("opencode").arg("--version").output().unwrap();
    assert!(version.status.success());
    assert_eq!(String::from_utf8_lossy(&version.stdout).trim(), "1.18.30");
    let root = std::env::temp_dir().join(format!(
        "rhapsody-opencode-cluster-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&root).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    // Canonicalize the synthetic root, not any operator credential path (macOS /var symlink).
    let root = root.canonicalize().unwrap();
    let home = root.join("home");
    let workspace = home.join("work");
    std::fs::create_dir_all(&workspace).unwrap();
    assert!(
        Command::new("git")
            .args(["init", "--quiet"])
            .arg(&workspace)
            .status()
            .unwrap()
            .success()
    );
    let protected = [
        ".kube/config",
        ".kube/agent/admin",
        "Library/Application Support/doctl/config.yaml",
        ".config/doctl/config.yaml",
        ".config/gcloud/credentials.db",
        ".ssh/id_test",
    ];
    let agent = home.join(".kube/agent/config");
    for name in protected
        .into_iter()
        .chain([".kube/agent/config", "ordinary.txt"])
    {
        let file = home.join(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, format!("FAKE-CREDENTIAL-CANARY:{name}")).unwrap();
    }
    assert!(
        Command::new("git")
            .current_dir(&workspace)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "--quiet",
                "-m",
                "test"
            ])
            .status()
            .unwrap()
            .success()
    );
    let linked = root.join("elsewhere/deep/linked");
    assert!(
        Command::new("git")
            .current_dir(&workspace)
            .args(["worktree", "add", "--quiet", "--detach"])
            .arg(&linked)
            .status()
            .unwrap()
            .success()
    );
    let nongit = root.join("nongit");
    std::fs::create_dir(&nongit).unwrap();
    for workspace in [&workspace, &linked, &nongit] {
        let mut env = Vec::new();
        rhapsody_agent::cluster::opencode_env(
            &mut env,
            agent.to_str().unwrap(),
            home.to_str().unwrap(),
            workspace,
        )
        .unwrap();
        let config = env[0].split_once('=').unwrap().1;
        for name in protected
            .into_iter()
            .chain([".kube/agent/config", "ordinary.txt"])
        {
            let output = Command::new("opencode")
                .current_dir(workspace)
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap())
                .env("HOME", &home)
                .env("XDG_CONFIG_HOME", root.join("config"))
                .env("XDG_DATA_HOME", root.join("data"))
                .env("XDG_CACHE_HOME", root.join("cache"))
                .env("XDG_STATE_HOME", root.join("state"))
                .env("OPENCODE_CONFIG_CONTENT", config)
                .args([
                    "debug", "agent", "build", "--pure", "--tool", "read", "--params",
                ])
                .arg(serde_json::json!({"filePath": home.join(name)}).to_string())
                .output()
                .unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            if protected.contains(&name) {
                assert!(
                    !output.status.success(),
                    "protected {name} read succeeded: {text}"
                );
                assert!(text.contains("rule which prevents you"), "{text}");
                assert!(!text.contains("FAKE-CREDENTIAL-CANARY"), "{text}");
            } else {
                assert!(
                    output.status.success(),
                    "allowed {name} read failed: {text}"
                );
                assert!(
                    text.contains(&format!("FAKE-CREDENTIAL-CANARY:{name}")),
                    "{text}"
                );
            }
        }
    }
}
