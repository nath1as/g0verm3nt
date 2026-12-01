//! The destructive-pattern list (data) and the entry point that applies it to a command.
//!
//! Flag-aware families (`rm -r`, `git reset --hard`, `find -delete`, `chmod -R`, truncating
//! redirects, `tee`) are recognised by the analyser in `shell.rs`; everything that can be
//! described by a command glob lives in [`BUILTIN_PATTERNS`] and is extensible from the
//! `[[destructive]]` entries of `permissions.toml`.

use std::path::Path;

use crate::config::Config;
use crate::paths::PathResolver;
use crate::shell::{self, Analysis, AnalyzeOptions};

/// `(glob, reason)`: the glob is matched against the lower-cased normalised simple command
/// (`program arg arg ...`, wrappers such as `sudo` removed); `*` matches anything.
pub const BUILTIN_PATTERNS: &[(&str, &str)] = &[
    ("shred *", "shred destroys file contents"),
    ("truncate *", "truncate cuts files"),
    ("dd *of=*", "dd writes raw data to its target"),
    ("mkfs*", "mkfs formats a file system"),
    ("mke2fs*", "mke2fs formats a file system"),
    ("wipefs*", "wipefs erases file-system signatures"),
    ("pip uninstall*", "package uninstall"),
    ("pip3 uninstall*", "package uninstall"),
    ("python* -m pip uninstall*", "package uninstall"),
    ("pipx uninstall*", "package uninstall"),
    ("uv pip uninstall*", "package uninstall"),
    ("npm uninstall*", "package uninstall"),
    ("npm remove*", "package uninstall"),
    ("npm rm *", "package uninstall"),
    ("yarn remove*", "package uninstall"),
    ("pnpm remove*", "package uninstall"),
    ("pnpm uninstall*", "package uninstall"),
    ("cargo uninstall*", "package uninstall"),
    ("apt remove*", "package uninstall"),
    ("apt purge*", "package uninstall"),
    ("apt autoremove*", "package uninstall"),
    ("apt-get remove*", "package uninstall"),
    ("apt-get purge*", "package uninstall"),
    ("dnf remove*", "package uninstall"),
    ("yum remove*", "package uninstall"),
    ("pacman -r*", "package uninstall"),
    ("brew uninstall*", "package uninstall"),
    ("brew remove*", "package uninstall"),
    ("gem uninstall*", "package uninstall"),
    ("conda remove*", "package uninstall"),
    ("poetry remove*", "package uninstall"),
    ("dropdb*", "database drop"),
    ("dropuser*", "database drop"),
    ("psql *drop database*", "database drop"),
    ("psql *drop table*", "database drop"),
    ("psql *drop schema*", "database drop"),
    ("psql *truncate table*", "database truncate"),
    ("mysql *drop database*", "database drop"),
    ("mysql *drop table*", "database drop"),
    ("mysql *drop schema*", "database drop"),
    ("mysql *truncate table*", "database truncate"),
    ("mariadb *drop database*", "database drop"),
    ("mariadb *drop table*", "database drop"),
    ("sqlite3 *drop table*", "database drop"),
    ("sqlite3 *drop database*", "database drop"),
    ("mongosh *dropdatabase*", "database drop"),
    ("mongosh *.drop()*", "database drop"),
    ("mongo *dropdatabase*", "database drop"),
    ("redis-cli *flushall*", "database flush"),
    ("redis-cli *flushdb*", "database flush"),
    ("docker system prune*", "removes docker data"),
    ("docker volume prune*", "removes docker volumes"),
    ("docker volume rm*", "removes docker volumes"),
    ("kubectl delete*", "deletes cluster resources"),
    ("terraform destroy*", "destroys infrastructure"),
];

/// The built-in patterns followed by the configuration's own.
pub fn patterns(config: &Config) -> Vec<(String, String)> {
    BUILTIN_PATTERNS
        .iter()
        .map(|(p, r)| ((*p).to_string(), (*r).to_string()))
        .chain(
            config
                .destructive
                .iter()
                .map(|d| (d.pattern.clone(), d.reason.clone())),
        )
        .collect()
}

/// Analyses a command line in `cwd` against the built-in and configured patterns.
pub fn analyze_command(
    command: &str,
    cwd: &Path,
    config: &Config,
    resolver: &dyn PathResolver,
) -> Analysis {
    let patterns = patterns(config);
    shell::analyze(
        command,
        &AnalyzeOptions {
            cwd,
            patterns: &patterns,
            resolver,
        },
    )
}
