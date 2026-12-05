//! Provision and launch the independent Git worker's repository-scoped token.
use anyhow::{Context, Result, bail};
use std::{ffi::OsString, io::Read, os::unix::process::CommandExt, path::PathBuf, process::Command};

fn credential_helper(host: &str, repository: &str, username: &str) -> String {
    format!("!f() {{ [ \"$1\" = get ] || exit 0; p= h= r=; while IFS= read -r line; do case \"$line\" in protocol=*) p=${{line#protocol=}};; host=*) h=${{line#host=}};; path=*) r=${{line#path=}};; esac; done; [ \"$p\" = https ] && [ \"$h\" = '{host}' ] || exit 0; case \"$r\" in '{repository}'|'{repository}.git'|'{repository}/info/lfs'|'{repository}.git/info/lfs') printf 'username={username}\\npassword=%s\\n' \"$JGT_SCOPED_GIT_TOKEN\";; esac; }}; f")
}

pub fn install(project: Option<PathBuf>) -> Result<()> {
    if jgt_core::sandbox_token::is_present() || std::path::Path::new(jgt_core::sandbox::SANDBOX_MARKER).exists() {
        bail!("configure a Git token only from the host");
    }
    let project = project.unwrap_or(std::env::current_dir()?).canonicalize()?;
    let mut token = String::new();
    std::io::stdin().take(514).read_to_string(&mut token).context("reading token from stdin")?;
    jgt_core::git_credentials::install(&jgt_core::paths::data_dir(), &project, &token)
        .context("storing the repository-scoped Git token")?;
    println!("Repository-scoped Git token stored for {}.", project.display());
    Ok(())
}

/// Called inside the Git worker's sandbox. The token is mounted as a file, never in argv.
pub fn run(host: String, repository: String, provider: String, command: Vec<OsString>) -> Result<()> {
    if !std::path::Path::new(jgt_core::sandbox::SANDBOX_MARKER).exists() || command.is_empty() {
        bail!("scoped Git runner requires an independent sandbox and a command");
    }
    let provider = match provider.as_str() {
        "github" => jgt_core::repository_identity::RepositoryProvider::GitHub,
        "gitlab" => jgt_core::repository_identity::RepositoryProvider::GitLab,
        _ => bail!("unsupported Git provider"),
    };
    jgt_core::repository_identity::RepositoryIdentity::new(&std::env::current_dir()?, provider, &host, &repository)?;
    let token = std::fs::read_to_string(jgt_core::git_credentials::MOUNT).context("reading the scoped Git credential")?;
    let token = token.trim();
    if token.len() < 8 || token.len() > 512 || !token.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)) {
        bail!("invalid scoped Git credential");
    }
    let username = match provider { jgt_core::repository_identity::RepositoryProvider::GitHub => "x-access-token", jgt_core::repository_identity::RepositoryProvider::GitLab => "oauth2" };
    // The helper answers only for HTTPS and the exact registered repository. Host credentials
    // are cleared first; no token is written to Git config, the worktree, argv or a log.
    let helper = credential_helper(&host, &repository, username);
    let mut child = Command::new(&command[0]);
    if std::env::var(jgt_core::team::HARNESS_ENV).as_deref() == Ok("codex")
        && command.get(1).is_some_and(|arg| arg == "exec")
    {
        // Codex normally strips *TOKEN* variables from shell commands. This sandbox has a
        // cleared host environment and contains only the explicitly scoped Git credential.
        child.arg("exec").args(["-c", "shell_environment_policy.ignore_default_excludes=true"]);
        child.args(&command[2..]);
    } else {
        child.args(&command[1..]);
    }
    child.env("JGT_SCOPED_GIT_TOKEN", token).env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_COUNT", "5")
        .env("GIT_CONFIG_KEY_0", "credential.helper").env("GIT_CONFIG_VALUE_0", "")
        .env("GIT_CONFIG_KEY_1", "credential.helper").env("GIT_CONFIG_VALUE_1", helper)
        .env("GIT_CONFIG_KEY_2", "credential.useHttpPath").env("GIT_CONFIG_VALUE_2", "true")
        .env("GIT_CONFIG_KEY_3", format!("url.https://{host}/{repository}.insteadOf"))
        .env("GIT_CONFIG_VALUE_3", format!("git@{host}:{repository}"))
        .env("GIT_CONFIG_KEY_4", format!("url.https://{host}/{repository}.insteadOf"))
        .env("GIT_CONFIG_VALUE_4", format!("ssh://git@{host}/{repository}"));
    match provider {
        jgt_core::repository_identity::RepositoryProvider::GitHub => { child.env("GH_TOKEN", token); }
        jgt_core::repository_identity::RepositoryProvider::GitLab => { child.env("GITLAB_TOKEN", token).env("GITLAB_HOST", host); }
    }
    Err(child.exec().into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, process::Stdio};

    fn fill(host: &str, path: &str) -> std::process::Output {
        let mut child = Command::new("git").args(["credential", "fill"]).env_clear()
            .env("PATH", "/usr/bin:/bin").env("GIT_TERMINAL_PROMPT", "0")
            .env("JGT_SCOPED_GIT_TOKEN", "fake_token_123")
            .env("GIT_CONFIG_COUNT", "2")
            .env("GIT_CONFIG_KEY_0", "credential.helper").env("GIT_CONFIG_VALUE_0", credential_helper("github.com", "acme/repo", "x-access-token"))
            .env("GIT_CONFIG_KEY_1", "credential.useHttpPath").env("GIT_CONFIG_VALUE_1", "true")
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
        write!(child.stdin.take().unwrap(), "protocol=https\nhost={host}\npath={path}\n\n").unwrap();
        child.wait_with_output().unwrap()
    }

    #[test]
    fn credential_helper_only_answers_for_the_bound_repository() {
        for path in ["acme/repo", "acme/repo.git", "acme/repo/info/lfs", "acme/repo.git/info/lfs"] {
            let good = fill("github.com", path);
            assert!(good.status.success());
            assert!(String::from_utf8_lossy(&good.stdout).contains("password=fake_token_123"));
        }
        for (host, path) in [("evil.test", "acme/repo"), ("github.com", "acme/other"), ("github.com", "acme/repo-extra"), ("github.com", "acme/other.git/info/lfs"), ("github.com", "acme/repo.git/info/lfs/extra")] {
            let denied = fill(host, path);
            assert!(!denied.status.success());
            assert!(!String::from_utf8_lossy(&denied.stdout).contains("fake_token_123"));
        }
    }
}
