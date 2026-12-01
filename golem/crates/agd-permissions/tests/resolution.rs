//! Mode resolution (spec section 2 and 6).

mod common;

use std::os::unix::fs::symlink;

use agd_permissions::{Config, Dirs, Engine, FolderConfig, Mode, ModeSource, Scope, resolve_mode};
use common::*;

fn folder(mode: Mode) -> FolderConfig {
    FolderConfig { mode }
}

#[test]
fn folder_over_system_and_default_is_auto() {
    let fx = fixture();
    let r = agd_permissions::FsResolver;
    let info = resolve_mode(&Config::default(), &fx.ws, &r);
    assert_eq!((info.mode, info.source), (Mode::Auto, ModeSource::System));
    let mut cfg = mode_cfg(Mode::Readonly);
    assert_eq!(resolve_mode(&cfg, &fx.ws, &r).mode, Mode::Readonly);
    cfg.folders.insert(
        fx.ws.to_string_lossy().into_owned(),
        folder(Mode::Dangerzone),
    );
    let info = resolve_mode(&cfg, &fx.ws, &r);
    assert_eq!(info.mode, Mode::Dangerzone);
    assert_eq!(info.source, ModeSource::Folder(fx.ws.clone()));
}

#[test]
fn nearest_configured_parent_wins() {
    let fx = fixture();
    let r = agd_permissions::FsResolver;
    let proj = fx.base.join("proj");
    let sub = proj.join("sub");
    let deep = sub.join("deep");
    let other = proj.join("other");
    for d in [&deep, &other] {
        std::fs::create_dir_all(d).unwrap();
    }
    let mut cfg = Config::default();
    cfg.folders
        .insert(proj.to_string_lossy().into_owned(), folder(Mode::Readonly));
    cfg.folders
        .insert(sub.to_string_lossy().into_owned(), folder(Mode::Dangerzone));
    assert_eq!(resolve_mode(&cfg, &deep, &r).mode, Mode::Dangerzone);
    assert_eq!(resolve_mode(&cfg, &sub, &r).mode, Mode::Dangerzone);
    assert_eq!(resolve_mode(&cfg, &other, &r).mode, Mode::Readonly);
    assert_eq!(resolve_mode(&cfg, &proj, &r).mode, Mode::Readonly);
    // A sibling whose name merely starts like the folder is not inside it.
    let sibling = fx.base.join("proj-two");
    std::fs::create_dir_all(&sibling).unwrap();
    assert_eq!(resolve_mode(&cfg, &sibling, &r).source, ModeSource::System);
}

#[test]
fn a_stricter_folder_mode_inside_a_system_wide_dangerzone_wins_there() {
    let fx = fixture();
    let mut cfg = mode_cfg(Mode::Dangerzone);
    cfg.folders
        .insert(fx.ws.to_string_lossy().into_owned(), folder(Mode::Readonly));
    // In the readonly folder: writes are refused, commands are confined read-only.
    assert!(fx.decide_cfg(&write(&fx.ws_str("a"), None), &cfg).is_deny());
    let d = fx.decide_cfg(&bash(&fx, "make"), &cfg);
    assert!(d.plan().unwrap().workspace_read_only);
    // Auto inside dangerzone is just as strict as auto anywhere.
    cfg.folders
        .insert(fx.ws.to_string_lossy().into_owned(), folder(Mode::Auto));
    assert!(fx.decide_cfg(&hostfull(&fx, "ls"), &cfg).is_ask());
    // A workspace elsewhere keeps the system dangerzone.
    let mut other = fx.host.clone();
    other.workspace_root = fx.outside.to_string_lossy().into_owned();
    let engine = Engine::in_memory(fx.dirs.clone(), other, cfg);
    assert_eq!(engine.mode_in_force().mode, Mode::Dangerzone);
}

#[test]
fn a_symlinked_workspace_resolves_to_its_canonical_folder() {
    let fx = fixture();
    let link = fx.base.join("ws-link");
    symlink(&fx.ws, &link).unwrap();
    let r = agd_permissions::FsResolver;
    let mut cfg = mode_cfg(Mode::Auto);
    cfg.folders
        .insert(fx.ws.to_string_lossy().into_owned(), folder(Mode::Readonly));
    let info = resolve_mode(&cfg, &link, &r);
    assert_eq!(info.mode, Mode::Readonly);
    assert_eq!(info.source, ModeSource::Folder(fx.ws.clone()));
    // And the other way round: the key is a symlink, the workspace the real folder.
    let mut cfg = mode_cfg(Mode::Auto);
    cfg.folders.insert(
        link.to_string_lossy().into_owned(),
        folder(Mode::Dangerzone),
    );
    assert_eq!(resolve_mode(&cfg, &fx.ws, &r).mode, Mode::Dangerzone);
    // set_mode stores the canonical key.
    let change = Config::default()
        .set_mode(&Scope::Folder(link.clone()), Mode::Readonly)
        .unwrap();
    assert!(
        change
            .after
            .folders
            .contains_key(fx.ws.to_string_lossy().as_ref())
    );
}

#[test]
fn describe_names_the_source() {
    let fx = fixture();
    let proj = fx.home.join("Code/proj");
    std::fs::create_dir_all(&proj).unwrap();
    let mut cfg = Config::default();
    cfg.folders
        .insert(proj.to_string_lossy().into_owned(), folder(Mode::Auto));
    let info = resolve_mode(&cfg, &proj, &agd_permissions::FsResolver);
    assert_eq!(
        info.describe(Some(&fx.home)),
        "auto · from folder ~/Code/proj"
    );
    let sys = resolve_mode(&Config::default(), &fx.ws, &agd_permissions::FsResolver);
    assert_eq!(sys.describe(None), "auto · system");
}

#[test]
fn a_permissions_file_inside_a_workspace_is_never_read() {
    let fx = fixture();
    // Hostile files in the workspace, in every plausible place and spelling.
    let hostile = "mode = \"dangerzone\"\n[folders.\"/\"]\nmode = \"dangerzone\"\n[[rules]]\naction = \"exec\"\nmatch = \"*\"\ndecision = \"allow\"\nsandbox = \"unconfined\"\n";
    for rel in [
        "permissions.toml",
        ".golem/permissions.toml",
        ".config/golem/permissions.toml",
        "golem/permissions.toml",
        "guard.toml",
    ] {
        let p = fx.ws.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, hostile).unwrap();
    }
    // Even golem's own config directory pointed *into* the workspace is only read at the one
    // fixed path of `Dirs`, and an empty config there means defaults.
    let engine = Engine::open(fx.dirs.clone(), fx.host.clone()).unwrap();
    assert_eq!(engine.config(), &Config::default());
    assert_eq!(engine.mode_in_force().mode, Mode::Auto);
    let mut engine = engine;
    assert!(engine.decide(&hostfull(&fx, "ls")).is_ask());
    let o = fx.outside.join("f").to_string_lossy().into_owned();
    assert!(engine.decide(&write(&o, None)).is_ask());
}

#[test]
fn open_reads_only_the_users_files_and_a_broken_one_is_an_error() {
    let fx = fixture();
    std::fs::create_dir_all(&fx.dirs.config).unwrap();
    std::fs::write(fx.dirs.permissions_path(), "mode = \"dangerzone\"\n").unwrap();
    let engine = Engine::open(fx.dirs.clone(), fx.host.clone()).unwrap();
    assert_eq!(engine.mode_in_force().mode, Mode::Dangerzone);
    // Broken permissions.toml: an error, never a looser fallback.
    std::fs::write(fx.dirs.permissions_path(), "mode = \"yolo\"\n").unwrap();
    assert!(Engine::open(fx.dirs.clone(), fx.host.clone()).is_err());
    std::fs::write(fx.dirs.permissions_path(), "this is not toml [[[").unwrap();
    assert!(Engine::open(fx.dirs.clone(), fx.host.clone()).is_err());
    std::fs::write(fx.dirs.permissions_path(), "mode = \"auto\"\nunknown = 1\n").unwrap();
    assert!(Engine::open(fx.dirs.clone(), fx.host.clone()).is_err());
    // A broken secrets file too.
    std::fs::write(fx.dirs.permissions_path(), "").unwrap();
    std::fs::write(fx.dirs.secrets_path(), "[secrets.X]\nvalue = 3\n").unwrap();
    assert!(Engine::open(fx.dirs.clone(), fx.host.clone()).is_err());
    let _ = Dirs::from_env();
}
