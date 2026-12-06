use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashSet},
    fs::{self, OpenOptions},
    io::{ErrorKind, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Host {
    pub name: String,
    pub host: String,
    pub user: String,
    pub port: Option<u16>,
    pub group: String,
    pub identity_file: String,
}

fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && !host.starts_with('-')
        && host
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-:%".contains(&c))
}

impl Host {
    pub fn alias(alias: &str) -> Self {
        Self {
            name: alias.into(),
            host: alias.into(),
            ..Self::default()
        }
    }

    pub fn argv(&self) -> Result<Vec<String>> {
        ensure!(!self.name.trim().is_empty(), "Enter a display name");
        ensure!(
            valid_host(&self.host),
            "Enter a hostname, IP address, or OpenSSH alias"
        );
        ensure!(
            self.user
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-@".contains(&c)),
            "Enter a valid SSH username"
        );
        ensure!(self.port != Some(0), "Port must be between 1 and 65535");
        ensure!(
            !self.identity_file.chars().any(char::is_control),
            "Enter a valid identity file path"
        );
        let mut argv = vec!["ssh".into()];
        if !self.user.is_empty() {
            argv.extend(["-l".into(), self.user.clone()]);
        }
        if let Some(port) = self.port {
            argv.extend(["-p".into(), port.to_string()]);
        }
        if !self.identity_file.is_empty() {
            argv.extend(["-i".into(), self.identity_file.clone()]);
        }
        argv.extend(["--".into(), self.host.clone()]);
        Ok(argv)
    }

    pub fn matches(&self, query: &str) -> bool {
        [&self.name, &self.host, &self.user, &self.group]
            .iter()
            .any(|value| value.to_lowercase().contains(query))
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct File {
    hosts: Vec<Host>,
}

pub fn store_path() -> PathBuf {
    tide_terminal::config::config_path().with_file_name("ssh-hosts.toml")
}

pub fn load(path: &Path) -> Result<Vec<Host>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(toml::from_str::<File>(&text)
            .context("Read saved SSH hosts")?
            .hosts),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error).context("Read saved SSH hosts"),
    }
}

pub fn change(
    path: &Path,
    previous: Option<&Host>,
    replacement: Option<Host>,
) -> Result<Vec<Host>> {
    let directory = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(directory)?;
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path.with_extension("lock"))?;
    lock.try_lock()
        .context("SSH hosts are being saved in another window")?;
    let mut hosts = load(path)?;
    if let Some(previous) = previous {
        let index = hosts
            .iter()
            .position(|host| host == previous)
            .context("This host changed in another window. Reopen SSH Manager to load it again.")?;
        hosts.remove(index);
    }
    if let Some(host) = replacement {
        host.argv()?;
        ensure!(
            !hosts
                .iter()
                .any(|entry| entry.name.eq_ignore_ascii_case(&host.name)),
            "A saved host already uses that name"
        );
        hosts.push(host);
    }
    hosts.sort_by_cached_key(|host| (host.group.to_lowercase(), host.name.to_lowercase()));
    let file = File { hosts };
    let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
    temporary.write_all(toml::to_string_pretty(&file)?.as_bytes())?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).context("Save SSH hosts")?;
    Ok(file.hosts)
}

/// Discover names only. OpenSSH evaluates the actual options when connecting.
pub fn aliases(home: &Path) -> Result<BTreeSet<String>> {
    fn read(
        path: &Path,
        dir: &Path,
        home: &Path,
        seen: &mut HashSet<PathBuf>,
        aliases: &mut BTreeSet<String>,
        depth: usize,
    ) -> Result<()> {
        if depth > 16 {
            return Ok(());
        }
        let path = match path.canonicalize() {
            Ok(path) => path,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        if !seen.insert(path.clone()) || !path.metadata()?.is_file() {
            return Ok(());
        }
        for line in fs::read_to_string(path)?.lines().map(str::trim) {
            let Some((keyword, value)) =
                line.split_once(|c: char| c == '=' || c.is_ascii_whitespace())
            else {
                continue;
            };
            if !keyword.eq_ignore_ascii_case("host") && !keyword.eq_ignore_ascii_case("include") {
                continue;
            }
            let value = value.trim_start().trim_start_matches('=').trim_start();
            let Ok(arguments) = shell_words::split(value) else {
                continue;
            };
            if keyword.eq_ignore_ascii_case("host") {
                aliases.extend(arguments.into_iter().filter(|arg| valid_host(arg)));
            } else {
                for argument in arguments {
                    let pattern = if let Some(relative) = argument.strip_prefix("~/") {
                        home.join(relative)
                    } else {
                        dir.join(argument)
                    };
                    let Some(pattern) = pattern.to_str() else {
                        continue;
                    };
                    let options = glob::MatchOptions {
                        require_literal_separator: true,
                        require_literal_leading_dot: true,
                        ..Default::default()
                    };
                    if let Ok(paths) = glob::glob_with(pattern, options) {
                        for included in paths.flatten() {
                            read(&included, dir, home, seen, aliases, depth + 1)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    let dir = home.join(".ssh");
    let mut names = BTreeSet::new();
    read(
        &dir.join("config"),
        &dir,
        home,
        &mut HashSet::new(),
        &mut names,
        0,
    )
    .context("Read OpenSSH aliases")?;
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_uses_separate_arguments_and_explicit_destination() {
        let host = Host {
            user: "alice".into(),
            port: Some(2222),
            identity_file: "~/keys/work key".into(),
            ..Host::alias("lab")
        };
        assert_eq!(
            host.argv().unwrap(),
            [
                "ssh",
                "-l",
                "alice",
                "-p",
                "2222",
                "-i",
                "~/keys/work key",
                "--",
                "lab"
            ]
        );
        assert_eq!(
            Host::alias("fe80::1%eth0").argv().unwrap(),
            ["ssh", "--", "fe80::1%eth0"]
        );
        for input in ["-oFoo", "a b", "x;false", "ssh://example", "user@host", "*"] {
            assert!(Host::alias(input).argv().is_err());
        }
    }

    #[test]
    fn saved_hosts_survive_reload_and_stale_edits_preserve_other_changes() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ssh-hosts.toml");
        let a = Host::alias("alpha");
        let b = Host::alias("beta");
        change(&path, None, Some(a.clone())).unwrap();
        change(&path, None, Some(b.clone())).unwrap();
        assert!(change(&path, None, Some(Host::alias("ALPHA"))).is_err());
        change(&path, Some(&a), Some(Host::alias("delta"))).unwrap();
        assert!(change(&path, Some(&a), None).is_err());
        assert_eq!(load(&path).unwrap(), [b.clone(), Host::alias("delta")]);
        assert_eq!(
            change(&path, Some(&b), None).unwrap(),
            [Host::alias("delta")]
        );
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn discovers_literal_aliases_and_glob_includes_without_evaluating_match() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".ssh");
        fs::create_dir_all(dir.join("config.d")).unwrap();
        fs::write(dir.join("config"), "Host alpha beta *.example !blocked # ignored\nInclude config.d/*.conf\nMatch exec \"ignored\"\n  HostName ignored\n").unwrap();
        fs::write(
            dir.join("config.d/work.conf"),
            "hOsT = group alpha\nInclude config\n",
        )
        .unwrap();
        assert_eq!(
            aliases(home.path())
                .unwrap()
                .into_iter()
                .collect::<Vec<_>>(),
            ["alpha", "beta", "group"]
        );
    }
}
