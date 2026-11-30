//! Opt-in cluster credential posture shared by both harnesses (STUDIO-2396).

/// Applied last, after posture-specific allowlists and credential injection, on every turn.
pub fn apply_env(env: &mut Vec<String>, kubeconfig: &str) {
    if kubeconfig.is_empty() {
        return;
    }
    env.retain(|kv| {
        !matches!(
            kv.split_once('=').map(|(k, _)| k),
            Some("KUBECONFIG" | "DIGITALOCEAN_ACCESS_TOKEN" | "DIGITALOCEAN_TOKEN" | "DO_TOKEN")
        )
    });
    env.push(format!("KUBECONFIG={kubeconfig}"));
}

pub fn credential_home() -> Result<String, crate::AgentError> {
    std::env::var("HOME")
        .ok()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| {
            crate::AgentError::Other(
                "agent_cluster_config_invalid: HOME is required for credential deny rules".into(),
            )
        })
}

/// These are harness guardrails, not an OS sandbox: shell patterns match command text.
fn credential_dirs(home: &str) -> Vec<String> {
    [
        ".kube",
        "Library/Application Support/doctl",
        ".config/doctl",
        ".config/gcloud",
        ".ssh",
    ]
    .into_iter()
    .map(|p| format!("{home}/{p}"))
    .collect()
}

fn shell_pattern(dir: &str, home: &str) -> String {
    // Cover absolute, ~/$HOME and relative spellings; a wildcard at each space also
    // matches shell-escaped spaces in macOS's Application Support directory.
    format!(
        "*{}*",
        dir.strip_prefix(home)
            .unwrap_or(dir)
            .trim_start_matches('/')
            .replace(' ', "*")
    )
}

/// Permission refusals are tool errors, not necessarily a failed turn. Log a fixed message,
/// without copying tool input/output (which may contain credentials), into the daemon log.
pub fn log_refusal(kubeconfig: &str, line: &[u8]) {
    if kubeconfig.is_empty() {
        return;
    }
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) else {
        return;
    };
    let denied = match value["type"].as_str() {
        Some("user") => value["message"]["content"]
            .as_array()
            .is_some_and(|blocks| {
                blocks.iter().any(|b| {
                    b["type"] == "tool_result"
                        && b["is_error"] == true
                        && denial_text(&b["content"].to_string())
                })
            }),
        Some("tool_use") => {
            value["part"]["state"]["status"] == "error"
                && denial_text(&value["part"]["state"]["error"].to_string())
        }
        Some("result") => value["permission_denials"]
            .as_array()
            .is_some_and(|denials| !denials.is_empty()),
        _ => false,
    };
    if denied {
        tracing::warn!(kubeconfig, "agent tool permission denied");
    }
}

fn denial_text(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    text.contains("permission")
        && (text.contains("denied")
            || text.contains("deny")
            || text.contains("not allowed")
            || text.contains("rejected"))
}

#[cfg(test)]
pub(crate) struct TestEnv(Vec<(&'static str, Option<std::ffi::OsString>)>);

#[cfg(test)]
impl TestEnv {
    /// Caller holds ENV_GUARD for writing.
    pub(crate) fn install() -> Self {
        let names = [
            "KUBECONFIG",
            "DIGITALOCEAN_ACCESS_TOKEN",
            "DIGITALOCEAN_TOKEN",
            "DO_TOKEN",
        ];
        let saved = names.iter().map(|&n| (n, std::env::var_os(n))).collect();
        for name in names {
            unsafe {
                std::env::set_var(name, "operator-sentinel");
            }
        }
        Self(saved)
    }
}

#[cfg(test)]
impl Drop for TestEnv {
    fn drop(&mut self) {
        for (name, value) in &self.0 {
            unsafe {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
    }
}

pub fn claude_settings(kubeconfig: &str, home: &str) -> serde_json::Value {
    let mut deny = Vec::new();
    for dir in credential_dirs(home) {
        if dir == format!("{home}/.kube")
            && let Ok(relative) = std::path::Path::new(kubeconfig).strip_prefix(&dir)
        {
            // A Claude allow rule cannot override a deny. Deny siblings of each component
            // instead of denying its ancestor directory. No credential directory is enumerated.
            let mut parent = format!("/{dir}");
            for component in relative.components() {
                let name = component.as_os_str().to_string_lossy();
                let mut prefix = String::new();
                for ch in name.chars() {
                    if !prefix.is_empty() {
                        deny.push(format!("Read({parent}/{prefix})"));
                    }
                    let escaped = match ch {
                        ']' | '[' | '\\' | '-' | '!' | '^' => format!("\\{ch}"),
                        _ => ch.to_string(),
                    };
                    deny.push(format!("Read({parent}/{prefix}[!{escaped}]*)"));
                    deny.push(format!("Read({parent}/{prefix}[!{escaped}]*/**)"));
                    if "*?[]\\".contains(ch) {
                        prefix.push('\\');
                    }
                    prefix.push(ch);
                }
                deny.push(format!("Read({parent}/{prefix}?*)"));
                deny.push(format!("Read({parent}/{prefix}?*/**)"));
                parent.push('/');
                parent.push_str(&prefix);
            }
        } else {
            deny.push(format!("Read(/{dir}/**)"));
        }
        deny.push(format!("Bash({})", shell_pattern(&dir, home)));
    }
    serde_json::json!({"permissions": {"deny": deny}})
}

/// Merge into the final inline configuration, after native/manager/brokered config selection.
pub fn opencode_env(
    env: &mut Vec<String>,
    kubeconfig: &str,
    home: &str,
    worktree: &std::path::Path,
) -> Result<(), crate::AgentError> {
    if kubeconfig.is_empty() {
        return Ok(());
    }
    let mut config: serde_json::Value = match env
        .iter()
        .rev()
        .find_map(|kv| kv.strip_prefix("OPENCODE_CONFIG_CONTENT="))
    {
        Some(text) => serde_json::from_str(text).map_err(|_| {
            crate::AgentError::Other(
                "agent_cluster_config_invalid: invalid OpenCode inline config".into(),
            )
        })?,
        None => serde_json::json!({}),
    };
    let object = config.as_object_mut().ok_or_else(|| {
        crate::AgentError::Other(
            "agent_cluster_config_invalid: OpenCode config must be an object".into(),
        )
    })?;
    let permissions = object
        .entry("permission")
        .or_insert_with(|| serde_json::json!({}));
    if let Some(action) = permissions.as_str() {
        *permissions = serde_json::json!({"*": action});
    }
    let permissions = permissions.as_object_mut().ok_or_else(|| {
        crate::AgentError::Other(
            "agent_cluster_config_invalid: invalid OpenCode permissions".into(),
        )
    })?;
    let default = permissions
        .get("*")
        .cloned()
        .unwrap_or_else(|| serde_json::json!("allow"));
    let explicit_default = permissions.contains_key("*");
    for tool in ["read", "bash"] {
        let rules = permissions.entry(tool).or_insert_with(|| {
            if explicit_default {
                serde_json::json!({"*": default.clone()})
            } else {
                serde_json::json!({})
            }
        });
        if let Some(action) = rules.as_str() {
            *rules = serde_json::json!({"*": action});
        }
        let rules = rules.as_object_mut().ok_or_else(|| {
            crate::AgentError::Other(
                "agent_cluster_config_invalid: invalid OpenCode tool permissions".into(),
            )
        })?;
        for dir in credential_dirs(home) {
            if tool == "read" {
                // OpenCode 1.18.30 asks for reads relative to instance.worktree, not absolute
                // paths. Keep absolute rules as well, but do not rely on them for native reads.
                let relative = opencode_read_path(&dir, worktree);
                // Non-Git instances use / as instance.worktree.
                let global = opencode_read_path(&dir, std::path::Path::new("/"));
                for path in [&dir, &relative, &global] {
                    rules.insert(path.clone(), serde_json::json!("deny"));
                    rules.insert(format!("{path}/*"), serde_json::json!("deny"));
                }
            } else {
                rules.insert(shell_pattern(&dir, home), serde_json::json!("deny"));
            }
        }
        if tool == "read"
            && default != "deny"
            && rules.get("*").is_none_or(|action| action != "deny")
            && std::path::Path::new(kubeconfig).starts_with(format!("{home}/.kube"))
        {
            rules.insert(kubeconfig.into(), serde_json::json!("allow"));
            rules.insert(
                opencode_read_path(kubeconfig, worktree),
                serde_json::json!("allow"),
            );
            rules.insert(
                opencode_read_path(kubeconfig, std::path::Path::new("/")),
                serde_json::json!("allow"),
            );
        }
    }
    env.retain(|kv| !kv.starts_with("OPENCODE_CONFIG_CONTENT="));
    env.push(format!("OPENCODE_CONFIG_CONTENT={config}"));
    Ok(())
}

/// Node's path.relative for the resolved absolute paths used by agent workspaces.
/// Purely lexical: never canonicalize or enumerate the operator's credential directories.
fn opencode_read_path(path: &str, worktree: &std::path::Path) -> String {
    let target = std::path::Path::new(path).components().collect::<Vec<_>>();
    let base = worktree.components().collect::<Vec<_>>();
    let common = target.iter().zip(&base).take_while(|(a, b)| a == b).count();
    let mut relative = std::path::PathBuf::new();
    for _ in common..base.len() {
        relative.push("..");
    }
    for component in &target[common..] {
        relative.push(component.as_os_str());
    }
    relative.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    #[test]
    fn opencode_native_read_paths_are_relative_to_the_instance_worktree() {
        for (worktree, expected) in [
            ("/fake/home/work", "../.kube/config"),
            ("/fake/home/work/deep", "../../.kube/config"),
            ("/elsewhere/work", "../../fake/home/.kube/config"),
            ("/fake/home", ".kube/config"),
            ("/", "fake/home/.kube/config"),
        ] {
            assert_eq!(
                super::opencode_read_path(
                    "/fake/home/.kube/config",
                    std::path::Path::new(worktree)
                ),
                expected
            );
        }
    }

    #[test]
    fn refusals_are_logged_without_tool_content_only_when_enabled() {
        #[derive(Clone)]
        struct Writer(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Writer {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let bytes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let writer = Writer(bytes.clone());
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            for line in [
                r#"{"type":"user","message":{"content":[{"type":"tool_result","is_error":true,"content":"permission denied: SECRET-CANARY"}]}}"#,
                r#"{"type":"tool_use","part":{"state":{"status":"error","error":"The user rejected permission to use this specific tool call: SECRET-CANARY"}}}"#,
                r#"{"type":"result","permission_denials":[{"tool_name":"Read","tool_input":"SECRET-CANARY"}]}"#,
            ] {
                super::log_refusal("", line.as_bytes());
                super::log_refusal("/agent/config", line.as_bytes());
            }
            super::log_refusal(
                "/agent/config",
                br#"{"type":"assistant","message":"permission denied: SECRET-CANARY"}"#,
            );
        });
        let logs = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        assert_eq!(
            logs.matches("agent tool permission denied").count(),
            3,
            "{logs}"
        );
        assert!(!logs.contains("SECRET-CANARY"));
    }

    #[test]
    fn claude_kubeconfig_exception_preserves_gitignore_denials_for_every_sibling() {
        // Claude documents file rules as gitignore patterns. Exercise their semantics with Git,
        // in a synthetic home: never enumerate or open the operator's credential directories.
        let root = std::env::temp_dir().join(format!(
            "rhapsody-cluster-{}-{}",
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
        let mut git = std::process::Command::new("git");
        git.arg("-C").arg(&root).args(["init", "--quiet"]);
        assert!(git.status().unwrap().success());
        for configured in ["agent-config", "agent/config"] {
            let settings =
                super::claude_settings(&format!("/fake/home/.kube/{configured}"), "/fake/home");
            let patterns = settings["permissions"]["deny"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|r| {
                    r.as_str()
                        .unwrap()
                        .strip_prefix("Read(/")
                        .and_then(|r| r.strip_suffix(')'))
                })
                .collect::<Vec<_>>()
                .join("\n");
            std::fs::write(root.join(".gitignore"), patterns).unwrap();
            let ignored = |path: &str| {
                std::process::Command::new("git")
                    .arg("-C")
                    .arg(&root)
                    .args([
                        "-c",
                        "core.excludesFile=/dev/null",
                        "check-ignore",
                        "--no-index",
                        "--quiet",
                        path,
                    ])
                    .status()
                    .unwrap()
                    .success()
            };
            assert!(
                !ignored(&format!("fake/home/.kube/{configured}")),
                "agent file must be accessible"
            );
            for path in [
                "config",
                "config.d/admin",
                "cache/token",
                "a",
                "agent-config-extra",
                "agent-other/token",
                "agent/admin",
                "agent/confi",
                "agent/config-extra",
            ] {
                assert!(
                    ignored(&format!("fake/home/.kube/{path}")),
                    "operator file {path} must be denied for exception {configured}"
                );
            }
        }
    }

    #[test]
    fn configured_environment_replaces_all_inherited_credentials() {
        let mut env = vec![
            "KUBECONFIG=/operator/admin".into(),
            "KUBECONFIG=/another/admin".into(),
            "DIGITALOCEAN_ACCESS_TOKEN=secret".into(),
            "DIGITALOCEAN_TOKEN=secret".into(),
            "DO_TOKEN=secret".into(),
            "PATH=/bin".into(),
        ];
        super::apply_env(&mut env, "/agent/config");
        assert_eq!(env, ["PATH=/bin", "KUBECONFIG=/agent/config"]);
    }

    #[test]
    fn unset_environment_is_byte_identical() {
        let original = vec!["KUBECONFIG=admin".into(), "DO_TOKEN=secret".into()];
        let mut env = original.clone();
        super::apply_env(&mut env, "");
        assert_eq!(env, original);
    }

    #[test]
    fn both_harnesses_deny_operator_credential_paths() {
        let settings = super::claude_settings("/agent/config", "/fake/home");
        let denies = settings["permissions"]["deny"].as_array().unwrap();
        let mut env = Vec::new();
        super::opencode_env(
            &mut env,
            "/agent/config",
            "/fake/home",
            std::path::Path::new("/fake/home/work"),
        )
        .unwrap();
        let config: serde_json::Value =
            serde_json::from_str(env[0].split_once('=').unwrap().1).unwrap();
        for dir in [
            "/fake/home/.kube",
            "/fake/home/Library/Application Support/doctl",
            "/fake/home/.config/doctl",
            "/fake/home/.config/gcloud",
            "/fake/home/.ssh",
        ] {
            assert!(denies.contains(&serde_json::json!(format!("Read(/{dir}/**)"))));
            let bash = format!(
                "*{}*",
                dir.strip_prefix("/fake/home/").unwrap().replace(' ', "*")
            );
            assert!(denies.contains(&serde_json::json!(format!("Bash({bash})"))));
            assert_eq!(config["permission"]["read"][format!("{dir}/*")], "deny");
            let relative = format!("../{}", dir.strip_prefix("/fake/home/").unwrap());
            assert_eq!(config["permission"]["read"][&relative], "deny");
            assert_eq!(
                config["permission"]["read"][format!("{relative}/*")],
                "deny"
            );
            assert_eq!(config["permission"]["bash"][bash], "deny");
        }
    }

    #[test]
    fn opencode_preserves_manager_posture_and_unset_config() {
        let original = vec![r#"OPENCODE_CONFIG_CONTENT={"permission":{"*":"deny","symphony_*":"allow"},"tools":{"bash":false}}"#.into()];
        let mut env = original.clone();
        super::opencode_env(
            &mut env,
            "",
            "/fake/home",
            std::path::Path::new("/fake/home/work"),
        )
        .unwrap();
        assert_eq!(env, original);
        super::opencode_env(
            &mut env,
            "/fake/home/.kube/agent-config",
            "/fake/home",
            std::path::Path::new("/fake/home/work"),
        )
        .unwrap();
        let config: serde_json::Value =
            serde_json::from_str(env[0].split_once('=').unwrap().1).unwrap();
        assert_eq!(config["permission"]["*"], "deny");
        assert_eq!(config["permission"]["read"]["*"], "deny");
        assert!(
            !config["permission"]["read"]
                .as_object()
                .unwrap()
                .values()
                .any(|a| a == "allow")
        );
        assert_eq!(config["permission"]["bash"]["*"], "deny");
        assert_eq!(config["permission"]["symphony_*"], "allow");
        assert_eq!(config["tools"]["bash"], false);
    }

    #[test]
    fn opencode_keeps_existing_permissions_and_orders_the_agent_file_exception_last() {
        let mut env = vec![r#"OPENCODE_CONFIG_CONTENT={"model":"existing/model","permission":{"read":{"*.env":"deny"},"bash":"ask"}}"#.into()];
        super::opencode_env(
            &mut env,
            "/fake/home/.kube/agent-config",
            "/fake/home",
            std::path::Path::new("/fake/home/work"),
        )
        .unwrap();
        let text = env[0].split_once('=').unwrap().1;
        let config: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(config["model"], "existing/model");
        assert_eq!(config["permission"]["bash"]["*"], "ask");
        assert_eq!(config["permission"]["read"]["*.env"], "deny");
        assert!(config["permission"]["read"].get("*").is_none());
        assert_eq!(config["permission"]["read"]["/fake/home/.kube/*"], "deny");
        assert_eq!(config["permission"]["read"]["../.kube/*"], "deny");
        assert_eq!(
            config["permission"]["read"]["../.kube/agent-config"],
            "allow"
        );
        assert_eq!(
            config["permission"]["read"]["/fake/home/.kube/agent-config"],
            "allow"
        );
        // OpenCode uses the last matching rule: JSON member order is part of the contract.
        assert!(
            text.find("/fake/home/.kube/*").unwrap()
                < text.find("/fake/home/.kube/agent-config").unwrap()
        );
        assert!(text.find("../.kube/*").unwrap() < text.find("../.kube/agent-config").unwrap());
    }
}
