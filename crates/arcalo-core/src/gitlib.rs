//! The git commands of the sync on libgit2, for systems without a `git` program (the Android
//! companion app; feature `embedded-git`).
//!
//! [`run`] takes the same arguments the sync passes to the system git and answers in git's
//! output format, so `gitsync` (tree sync, merge with the server, conflicts, the mass-deletion
//! guard, the restore check) is the same code on every device. Only the commands and options
//! the sync uses are understood; anything else is refused as an unknown command.
//!
//! HTTPS goes through libgit2's OpenSSL. The access token is given to the server when it asks
//! for credentials (HTTP Basic, `x-access-token`), only for HTTP(S) remotes, never written to
//! `.git/config`. The proxy and `http.sslVerify` of the network settings apply; a pinned public
//! key (`http.pinnedPubkey`) is not supported here and refuses the connection instead.

use std::cell::Cell;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use git2::{
    CertificateCheckStatus, Cred, CredentialType, Delta, DiffFindOptions, DiffOptions, Direction, ErrorClass,
    ErrorCode, FetchOptions, IndexAddOption, ObjectType, Oid, ProxyOptions, PushOptions, RemoteCallbacks, Repository,
    ResetType, Signature, Tree, build::CheckoutBuilder,
};

use super::{Git, GitOutput};

/// Whether [`Git::new`] uses libgit2: always on Android and iOS; in tests of this crate when
/// `ARCALO_TEST_EMBEDDED_GIT` is set (the sync's tests then run on libgit2).
pub(super) fn default_on() -> bool {
    cfg!(any(target_os = "android", target_os = "ios"))
        || (cfg!(test) && std::env::var_os("ARCALO_TEST_EMBEDDED_GIT").is_some())
}

/// The CA bundle libgit2's OpenSSL checks servers against (Android: written by [`init_tls`]).
static CA_FILE: OnceLock<PathBuf> = OnceLock::new();
/// The system's certificates of that bundle, and the ones last added to it.
static SYSTEM_PEM: OnceLock<String> = OnceLock::new();
static ADDED: std::sync::Mutex<Added> = std::sync::Mutex::new(Added { user: String::new(), profile: String::new() });

/// Certificates in the bundle besides the system's.
struct Added {
    /// Installed by the user on the phone ([`set_user_certificates`]).
    user: String,
    /// The extra CA of the Git sync's network profile (`http.sslCAInfo`, [`set_profile_certificates`]).
    profile: String,
}

/// Writes the CA bundle for HTTPS into `dir` and points libgit2 at it: the system's
/// certificates (Android: `/system/etc/security/cacerts`, the updatable store of Android 14 and
/// later), else Mozilla's root store compiled in. Called once at the start of the app.
pub fn init_tls(dir: &Path) -> crate::Result<PathBuf> {
    let mut pem = String::new();
    for d in ["/apex/com.android.conscrypt/cacerts", "/system/etc/security/cacerts"] {
        let Ok(rd) = fs::read_dir(d) else { continue };
        let mut files: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        files.sort();
        for f in files {
            // Each file holds one certificate in PEM, followed by its description as text.
            if let Ok(text) = fs::read_to_string(&f)
                && let (Some(a), Some(b)) =
                    (text.find("-----BEGIN CERTIFICATE-----"), text.find("-----END CERTIFICATE-----"))
                && a < b
            {
                pem.push_str(&text[a..b + "-----END CERTIFICATE-----".len()]);
                pem.push('\n');
            }
        }
        if !pem.is_empty() {
            break;
        }
    }
    #[cfg(target_os = "android")]
    if pem.is_empty() {
        use base64::Engine;
        for der in webpki_root_certs::TLS_SERVER_ROOT_CERTS {
            pem.push_str("-----BEGIN CERTIFICATE-----\n");
            let b64 = base64::engine::general_purpose::STANDARD.encode(der.as_ref());
            for chunk in b64.as_bytes().chunks(64) {
                pem.push_str(std::str::from_utf8(chunk).unwrap_or_default());
                pem.push('\n');
            }
            pem.push_str("-----END CERTIFICATE-----\n");
        }
    }
    fs::create_dir_all(dir)?;
    let file = dir.join("git-ca.pem");
    if !pem.is_empty() {
        replace_file(&file, &pem)?;
        // SAFETY: called once at start-up, before any git operation runs.
        unsafe { git2::opts::set_ssl_cert_file(&file) }.map_err(|e| crate::Error::State(e.message().to_owned()))?;
        let _ = CA_FILE.set(file.clone());
        let _ = SYSTEM_PEM.set(pem);
    }
    Ok(file)
}

/// The certificates the user installed on the phone (Einstellungen → Sicherheit →
/// Verschlüsselung & Anmeldedaten), as PEM, added to the bundle of [`init_tls`]: Android lets an
/// app trust them when its network security config says so (`src-tauri/gen/android`, for a
/// company's proxy that inspects HTTPS). Rewrites the bundle only when they changed; `true` then.
pub fn set_user_certificates(pem: &str) -> crate::Result<bool> {
    add_certificates(|a| &mut a.user, certificates_only(pem))
}

/// The extra CA of the network profile (the file `git` names in `http.sslCAInfo`: the shell's
/// bundle of that CA and the system's roots), added to the bundle of [`init_tls`], as `http.sslCAInfo`
/// adds it for the program; a `Git` without one takes it out again. `true` when the bundle was
/// rewritten.
fn set_profile_certificates(git: &Git) -> crate::Result<bool> {
    add_certificates(|a| &mut a.profile, profile_certificates(git))
}

/// The certificates of the file in `http.sslCAInfo` (empty without one).
fn profile_certificates(git: &Git) -> String {
    config(git, "http.sslCAInfo")
        .and_then(|p| fs::read_to_string(p).ok())
        .map(|t| certificates_only(&t))
        .unwrap_or_default()
}

/// Sets one part of [`Added`] and rewrites the bundle when it changed.
fn add_certificates(part: impl Fn(&mut Added) -> &mut String, pem: String) -> crate::Result<bool> {
    let (Some(file), Some(system)) = (CA_FILE.get(), SYSTEM_PEM.get()) else { return Ok(false) };
    let mut added = ADDED.lock().unwrap_or_else(|e| e.into_inner());
    if *part(&mut added) == pem {
        return Ok(false);
    }
    *part(&mut added) = pem;
    // A connection that starts meanwhile reads the old bundle or the new one, never half of it.
    replace_file(file, &format!("{system}{}{}", added.user, added.profile))?;
    // SAFETY: libgit2 reads the file when a TLS connection starts; the path stays the same.
    unsafe { git2::opts::set_ssl_cert_file(file) }.map_err(|e| crate::Error::State(e.message().to_owned()))?;
    Ok(true)
}

/// Writes `text` to a file beside `file`, then renames it over `file` (atomic on one file system).
fn replace_file(file: &Path, text: &str) -> std::io::Result<()> {
    let tmp = file.with_extension("pem.tmp");
    fs::write(&tmp, text)?;
    fs::rename(&tmp, file).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

/// The `CERTIFICATE` blocks of `pem`, each on its own lines; anything else is dropped.
fn certificates_only(pem: &str) -> String {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let mut out = String::new();
    let mut rest = pem;
    while let Some(a) = rest.find(BEGIN) {
        let Some(b) = rest[a..].find(END) else { break };
        out.push_str(&rest[a..a + b + END.len()]);
        out.push('\n');
        rest = &rest[a + b + END.len()..];
    }
    out
}

/// Runs the git command `args` in `cwd`. Never fails: errors come back as git's would, a
/// non-zero exit with the reason in `stderr`.
pub(super) fn run(git: &Git, cwd: Option<&Path>, args: &[&str]) -> GitOutput {
    set_timeouts(git.timeout);
    #[cfg(test)]
    {
        static SYSTEM: OnceLock<()> = OnceLock::new();
        SYSTEM.get_or_init(|| {
            let dir = super::test_system_config();
            // SAFETY: a global libgit2 option, set once before the first repository is opened.
            unsafe {
                let _ = git2::opts::set_search_path(git2::ConfigLevel::System, dir.as_os_str());
            }
        });
    }
    if super::is_network(args)
        && let Err(e) = set_profile_certificates(git)
    {
        return GitOutput { ok: false, stdout: String::new(), stderr: format!("error: CA bundle: {e}") };
    }
    let (config, rest) = split_config(args);
    let mut out = String::new();
    match dispatch(git, cwd, &config, &rest, &mut out) {
        Ok(true) => GitOutput { ok: true, stdout: out, stderr: String::new() },
        Ok(false) => GitOutput { ok: false, stdout: out, stderr: String::new() },
        Err(e) => GitOutput { ok: false, stdout: String::new(), stderr: describe(&e) },
    }
}

/// libgit2's network timeouts: how long connecting may take and how long one read or write may
/// wait (a stalled transfer, not the total time). Global options: set again when another `Git`
/// (the setup's check with its shorter timeout) ran before.
fn set_timeouts(timeout: Duration) {
    static LAST: std::sync::Mutex<Option<Duration>> = std::sync::Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if *last == Some(timeout) {
        return;
    }
    let ms = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
    // SAFETY: global libgit2 options; a connection that started already keeps its values.
    unsafe {
        let _ = git2::opts::set_server_connect_timeout_in_milliseconds(ms.min(30_000));
        let _ = git2::opts::set_server_timeout_in_milliseconds(ms);
    }
    *last = Some(timeout);
}

/// git's wording for a libgit2 error, so the sync classifies it like the program's
/// (`failure_message`: sign-in, not reachable, locked, …).
fn describe(e: &git2::Error) -> String {
    let msg = e.message();
    if msg.contains(REMOTE_REJECTED) {
        return msg.to_owned();
    }
    if e.code() == ErrorCode::Auth || msg.contains("authentication") || msg.contains("401") {
        return format!("fatal: Authentication failed: {msg}");
    }
    if e.code() == ErrorCode::Locked {
        return format!("fatal: Unable to create 'index.lock': File exists. {msg}");
    }
    if e.code() == ErrorCode::NotFastForward || msg.contains("non-fastforward") || msg.contains("not present locally") {
        return format!("! [rejected] (non-fast-forward) {msg}");
    }
    match e.class() {
        ErrorClass::Net | ErrorClass::Http | ErrorClass::Ssl | ErrorClass::Ssh => {
            format!("fatal: unable to access remote: {msg}")
        }
        ErrorClass::Os | ErrorClass::Filesystem => format!("error: {msg}"),
        _ => format!("fatal: {msg}"),
    }
}

/// Leading `-c key=value` pairs (the identity of a commit) and the command after them.
fn split_config<'a>(args: &[&'a str]) -> (Vec<(&'a str, &'a str)>, Vec<&'a str>) {
    let mut config = vec![];
    let mut i = 0;
    while i + 1 < args.len() && args[i] == "-c" {
        if let Some((k, v)) = args[i + 1].split_once('=') {
            config.push((k, v));
        }
        i += 2;
    }
    (config, args[i..].to_vec())
}

fn err(msg: impl AsRef<str>) -> git2::Error {
    git2::Error::from_str(msg.as_ref())
}

fn open(cwd: Option<&Path>) -> Result<Repository, git2::Error> {
    let dir = cwd.ok_or_else(|| err("not a git repository"))?;
    Repository::open(dir)
}

/// The options of a command (`-q`, `-z`, …) and its other arguments, split at `--`.
struct Parsed<'a> {
    flags: Vec<&'a str>,
    words: Vec<&'a str>,
    paths: Vec<&'a str>,
}

impl Parsed<'_> {
    fn has(&self, f: &str) -> bool {
        self.flags.contains(&f)
    }
}

fn parse<'a>(args: &[&'a str]) -> Parsed<'a> {
    let mut p = Parsed { flags: vec![], words: vec![], paths: vec![] };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match *a {
            "--" => {
                p.paths.extend(it.by_ref());
                break;
            }
            "-m" | "-s" | "--branch" | "--depth" => {
                p.flags.push(a);
                if let Some(v) = it.next() {
                    p.flags.push(v);
                }
            }
            a if a.starts_with('-') && a.len() > 1 => p.flags.push(a),
            a => p.words.push(a),
        }
    }
    p
}

/// The value after the option `name` (`-m <msg>`).
fn value<'a>(p: &Parsed<'a>, name: &str) -> Option<&'a str> {
    p.flags.iter().position(|f| *f == name).and_then(|i| p.flags.get(i + 1)).copied()
}

fn dispatch(
    git: &Git,
    cwd: Option<&Path>,
    config: &[(&str, &str)],
    args: &[&str],
    out: &mut String,
) -> Result<bool, git2::Error> {
    let Some((&cmd, rest)) = args.split_first() else { return Err(err("no command")) };
    let p = parse(rest);
    match cmd {
        "--version" => {
            let v = git2::Version::get();
            let (a, b, c) = v.libgit2_version();
            let _ = writeln!(out, "git version {a}.{b}.{c} (libgit2)");
            Ok(true)
        }
        "init" => {
            let dir = cwd.ok_or_else(|| err("no folder"))?;
            Repository::init(dir)?;
            Ok(true)
        }
        "rev-parse" => rev_parse(&open(cwd)?, &p, out),
        "config" => {
            // Only the working tree's own configuration: `config <key>` and `config <key> <value>`.
            let repo = open(cwd)?;
            match p.words.as_slice() {
                [key] => match repo.config()?.open_level(git2::ConfigLevel::Local)?.get_string(key) {
                    Ok(v) => {
                        let _ = writeln!(out, "{v}");
                        Ok(true)
                    }
                    Err(e) if e.code() == ErrorCode::NotFound => Ok(false),
                    Err(e) => Err(e),
                },
                [key, value] => {
                    repo.config()?.open_level(git2::ConfigLevel::Local)?.set_str(key, value)?;
                    Ok(true)
                }
                _ => Err(err("config: unsupported arguments")),
            }
        }
        "symbolic-ref" => {
            let repo = open(cwd)?;
            match p.words.as_slice() {
                ["HEAD"] => {
                    let head = repo.find_reference("HEAD")?;
                    match head.symbolic_target()? {
                        Some(t) => {
                            let _ = writeln!(out, "{t}");
                            Ok(true)
                        }
                        None => Ok(false),
                    }
                }
                ["HEAD", target] => {
                    repo.set_head(target)?;
                    Ok(true)
                }
                _ => Err(err("symbolic-ref: unsupported arguments")),
            }
        }
        "reset" => {
            let repo = open(cwd)?;
            let target = p.words.first().copied().unwrap_or("HEAD");
            let obj = repo.revparse_single(target)?.peel(ObjectType::Commit)?;
            if p.has("--hard") {
                let mut co = CheckoutBuilder::new();
                co.force();
                repo.reset(&obj, ResetType::Hard, Some(&mut co))?;
            } else if p.has("--soft") {
                repo.reset(&obj, ResetType::Soft, None)?;
            } else {
                repo.reset(&obj, ResetType::Mixed, None)?;
            }
            repo.cleanup_state()?;
            Ok(true)
        }
        "remote" => {
            let repo = open(cwd)?;
            match p.words.as_slice() {
                ["get-url", name] => match repo.find_remote(name) {
                    Ok(r) => {
                        let _ = writeln!(out, "{}", r.url().unwrap_or_default());
                        Ok(true)
                    }
                    Err(e) if e.code() == ErrorCode::NotFound => Ok(false),
                    Err(e) => Err(e),
                },
                ["add", name, url] => {
                    repo.remote(name, url)?;
                    Ok(true)
                }
                ["set-url", name, url] => {
                    repo.remote_set_url(name, url)?;
                    Ok(true)
                }
                _ => Err(err("remote: unsupported arguments")),
            }
        }
        "ls-remote" => ls_remote(git, cwd, &p, out),
        "fetch" => {
            let repo = open(cwd)?;
            let [name, spec] = p.words.as_slice() else { return Err(err("fetch: unsupported arguments")) };
            let mut remote = repo.find_remote(name)?;
            let url = remote.url().unwrap_or_default().to_owned();
            let attempts = Cell::new(0);
            let mut fo = FetchOptions::new();
            fo.remote_callbacks(callbacks(git, &url, &attempts));
            fo.proxy_options(proxy(git)?);
            fo.download_tags(git2::AutotagOption::None);
            // Shallow over the network only, as with `clone`.
            if let Some(d) = value(&p, "--depth").and_then(|d| d.parse().ok())
                && super::is_http(&url)
            {
                fo.depth(d);
            }
            remote.fetch(&[*spec], Some(&mut fo), None)?;
            Ok(true)
        }
        "show" | "cat-file" => {
            let repo = open(cwd)?;
            let spec = p.words.last().copied().unwrap_or_default();
            match blob_of(&repo, spec)? {
                Some(id) => {
                    let blob = repo.find_blob(id)?;
                    out.push_str(&String::from_utf8_lossy(blob.content()));
                    Ok(true)
                }
                None if cmd == "show" => Ok(false),
                None => Err(err(format!("Not a valid object name {spec}"))),
            }
        }
        "add" => {
            let repo = open(cwd)?;
            let mut index = repo.index()?;
            if p.has("-A") {
                // `--force`: ignore rules (a `.gitignore` from the server) keep no file of the mirror off.
                let opt = if p.has("--force") { IndexAddOption::FORCE } else { IndexAddOption::DEFAULT };
                index.add_all(["*"], opt, None)?;
                index.update_all(["*"], None)?;
            } else {
                for path in &p.paths {
                    let full = repo.workdir().ok_or_else(|| err("bare repository"))?.join(path);
                    if full.is_file() {
                        index.add_path(Path::new(path))?;
                    } else {
                        let _ = index.remove_path(Path::new(path));
                    }
                }
            }
            index.write()?;
            Ok(true)
        }
        "diff" => diff(&open(cwd)?, &p, out),
        "ls-tree" => {
            let repo = open(cwd)?;
            let rev = p.words.first().copied().unwrap_or("HEAD");
            let tree = repo.revparse_single(rev)?.peel_to_tree()?;
            tree.walk(git2::TreeWalkMode::PreOrder, |dir, entry| {
                if entry.kind() == Some(ObjectType::Blob) {
                    out.push_str(dir);
                    out.push_str(entry.name().unwrap_or_default());
                    out.push('\0');
                }
                git2::TreeWalkResult::Ok
            })?;
            Ok(true)
        }
        "commit" => commit(&open(cwd)?, config, &p, out),
        "push" => push(git, &open(cwd)?, &p),
        "merge-base" => {
            let repo = open(cwd)?;
            let [a, b] = p.words.as_slice() else { return Err(err("merge-base: unsupported arguments")) };
            let a = repo.revparse_single(a)?.peel(ObjectType::Commit)?.id();
            let b = repo.revparse_single(b)?.peel(ObjectType::Commit)?.id();
            if p.has("--is-ancestor") {
                return Ok(a == b || repo.graph_descendant_of(b, a)?);
            }
            match repo.merge_base(a, b) {
                Ok(id) => {
                    let _ = writeln!(out, "{id}");
                    Ok(true)
                }
                Err(e) if e.code() == ErrorCode::NotFound => Ok(false),
                Err(e) => Err(e),
            }
        }
        "checkout" => {
            let repo = open(cwd)?;
            let rev = p.words.first().copied().unwrap_or("HEAD");
            let obj = repo.revparse_single(rev)?.peel(ObjectType::Commit)?;
            let mut co = CheckoutBuilder::new();
            co.force().disable_pathspec_match(true);
            for path in &p.paths {
                co.path(*path)?;
            }
            repo.checkout_tree(&obj, Some(&mut co))?;
            Ok(true)
        }
        "rm" => {
            let repo = open(cwd)?;
            let mut index = repo.index()?;
            let work = repo.workdir().ok_or_else(|| err("bare repository"))?.to_path_buf();
            for path in &p.paths {
                let _ = index.remove_path(Path::new(path));
                if p.has("-r") {
                    let _ = index.remove_dir(Path::new(path), 0);
                }
                // `--cached`: the index only, the working tree keeps the files.
                let full = work.join(path);
                if !p.has("--cached") && full.is_file() {
                    fs::remove_file(&full).map_err(|e| err(e.to_string()))?;
                }
            }
            index.write()?;
            Ok(true)
        }
        "merge" => {
            // Only `merge --no-commit -s ours <commit>`: the next commit gets `<commit>` as its
            // second parent; index and working tree stay as they are.
            let repo = open(cwd)?;
            if value(&p, "-s") != Some("ours") || !p.has("--no-commit") {
                return Err(err("merge: only the strategy ours without commit is supported"));
            }
            let theirs = p.words.first().ok_or_else(|| err("merge: no commit"))?;
            let id = repo.revparse_single(theirs)?.peel(ObjectType::Commit)?.id();
            let git_dir = repo.path().to_path_buf();
            fs::write(git_dir.join("MERGE_HEAD"), format!("{id}\n")).map_err(|e| err(e.to_string()))?;
            fs::write(git_dir.join("MERGE_MODE"), "no-ff").map_err(|e| err(e.to_string()))?;
            Ok(true)
        }
        "log" => log_raw(&open(cwd)?, &p, out),
        "clone" => {
            let [url, dest] = p.paths.as_slice() else { return Err(err("clone: unsupported arguments")) };
            let attempts = Cell::new(0);
            let mut fo = FetchOptions::new();
            fo.remote_callbacks(callbacks(git, url, &attempts));
            fo.proxy_options(proxy(git)?);
            // libgit2 fetches shallow over the network only (git ignores the depth for a local
            // repository as well).
            if let Some(d) = value(&p, "--depth").and_then(|d| d.parse().ok())
                && super::is_http(url)
            {
                fo.depth(d);
            }
            let mut b = git2::build::RepoBuilder::new();
            b.fetch_options(fo);
            if let Some(branch) = value(&p, "--branch") {
                b.branch(branch)?;
            }
            b.clone(url, Path::new(dest))?;
            Ok(true)
        }
        other => Err(err(format!("'{other}' is not supported by the built-in git"))),
    }
}

/// `<rev>:<path>` (`:<path>` = the index): the blob, `None` when there is no such file.
fn blob_of(repo: &Repository, spec: &str) -> Result<Option<Oid>, git2::Error> {
    let Some((rev, path)) = spec.split_once(':') else {
        return Ok(repo.revparse_single(spec).ok().map(|o| o.id()));
    };
    if rev.is_empty() {
        let index = repo.index()?;
        return Ok(index.get_path(Path::new(path), 0).map(|e| e.id));
    }
    let Ok(obj) = repo.revparse_single(rev) else { return Ok(None) };
    let tree = obj.peel_to_tree()?;
    match tree.get_path(Path::new(path)) {
        Ok(entry) => Ok(Some(entry.id())),
        Err(e) if e.code() == ErrorCode::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn rev_parse(repo: &Repository, p: &Parsed, out: &mut String) -> Result<bool, git2::Error> {
    let what = p.words.first().copied().unwrap_or("HEAD");
    let id = if what.contains(':') {
        blob_of(repo, what)?
    } else {
        match repo.revparse_single(what) {
            Ok(o) => Some(o.peel(ObjectType::Commit).map(|c| c.id()).unwrap_or(o.id())),
            Err(_) => None,
        }
    };
    let Some(id) = id else { return Ok(false) };
    if p.has("--short") {
        let _ = writeln!(out, "{}", &id.to_string()[..7]);
    } else {
        let _ = writeln!(out, "{id}");
    }
    Ok(true)
}

fn ls_remote(git: &Git, cwd: Option<&Path>, p: &Parsed, out: &mut String) -> Result<bool, git2::Error> {
    let target = p.words.first().copied().ok_or_else(|| err("ls-remote: no remote"))?;
    let pattern = p.words.get(1).copied();
    // `origin` of the working tree, or an address (the connection test of the settings).
    let repo = if target == "origin" { Some(open(cwd)?) } else { None };
    let mut remote = match &repo {
        Some(r) => r.find_remote(target)?,
        None => git2::Remote::create_detached(target)?,
    };
    let url = remote.url().unwrap_or_default().to_owned();
    let attempts = Cell::new(0);
    let conn = remote.connect_auth(Direction::Fetch, Some(callbacks(git, &url, &attempts)), Some(proxy(git)?))?;
    for head in conn.list()? {
        let name = head.name();
        if !name.starts_with("refs/heads/") || pattern.is_some_and(|pat| pat != name) {
            continue;
        }
        let _ = writeln!(out, "{}\t{name}", head.oid());
    }
    Ok(true)
}

fn head_tree(repo: &Repository) -> Option<Tree<'_>> {
    repo.head().ok().and_then(|h| h.peel_to_tree().ok())
}

/// One line of `--name-only` / `--name-status`, `-z` separated.
fn delta_path(d: &git2::DiffDelta) -> String {
    let file = if d.status() == Delta::Deleted { d.old_file() } else { d.new_file() };
    file.path().map(|p| p.to_string_lossy().replace('\\', "/")).unwrap_or_default()
}

fn status_letter(s: Delta) -> char {
    match s {
        Delta::Added => 'A',
        Delta::Deleted => 'D',
        Delta::Renamed => 'R',
        Delta::Copied => 'C',
        Delta::Typechange => 'T',
        _ => 'M',
    }
}

fn diff(repo: &Repository, p: &Parsed, out: &mut String) -> Result<bool, git2::Error> {
    let mut opts = DiffOptions::new();
    opts.include_typechange(true);
    let mut d = if p.has("--cached") {
        // Index against HEAD (or against nothing before the first commit).
        let base = match p.words.first() {
            Some(rev) => Some(repo.revparse_single(rev)?.peel_to_tree()?),
            None => head_tree(repo),
        };
        let index = repo.index()?;
        repo.diff_tree_to_index(base.as_ref(), Some(&index), Some(&mut opts))?
    } else {
        let [from, to] = p.words.as_slice() else { return Err(err("diff: unsupported arguments")) };
        let from = repo.revparse_single(from)?.peel_to_tree()?;
        let to = repo.revparse_single(to)?.peel_to_tree()?;
        repo.diff_tree_to_tree(Some(&from), Some(&to), Some(&mut opts))?
    };
    if p.has("-M") {
        let mut find = DiffFindOptions::new();
        find.renames(true);
        d.find_similar(Some(&mut find))?;
    }
    let only_deleted = p.has("--diff-filter=D");
    for delta in d.deltas() {
        if only_deleted && delta.status() != Delta::Deleted {
            continue;
        }
        if p.has("--raw") {
            // `:<mode> <mode> <old id> <new id> <status>` (full ids, as with `--no-abbrev`).
            let (old, new) = (delta.old_file(), delta.new_file());
            let _ = write!(
                out,
                ":{:06o} {:06o} {} {} {}\0",
                u32::from(old.mode()),
                u32::from(new.mode()),
                old.id(),
                new.id(),
                status_letter(delta.status())
            );
        }
        if p.has("--name-status") || p.has("--raw") {
            if !p.has("--raw") {
                out.push(status_letter(delta.status()));
                out.push('\0');
            }
            // Like git: a rename lists the old path before the new one.
            if delta.status() == Delta::Renamed {
                out.push_str(
                    &delta.old_file().path().map(|p| p.to_string_lossy().replace('\\', "/")).unwrap_or_default(),
                );
                out.push('\0');
            }
        }
        out.push_str(&delta_path(&delta));
        out.push('\0');
    }
    Ok(true)
}

fn commit(repo: &Repository, config: &[(&str, &str)], p: &Parsed, out: &mut String) -> Result<bool, git2::Error> {
    let msg = value(p, "-m").unwrap_or("Arcalo");
    let get = |k: &str| config.iter().find(|(n, _)| *n == k).map(|(_, v)| *v);
    let sig = Signature::now(get("user.name").unwrap_or("Arcalo"), get("user.email").unwrap_or("arcalo@localhost"))?;
    let mut index = repo.index()?;
    let tree = repo.find_tree(index.write_tree()?)?;
    let mut parents = vec![];
    if let Ok(head) = repo.head().and_then(|h| h.peel_to_commit()) {
        parents.push(head);
    }
    let merge_head = repo.path().join("MERGE_HEAD");
    if let Ok(text) = fs::read_to_string(&merge_head) {
        let id = Oid::from_str(text.trim())?;
        parents.push(repo.find_commit(id)?);
    }
    if parents.len() < 2 && parents.first().is_some_and(|h| h.tree_id() == tree.id()) {
        let _ = writeln!(out, "nothing to commit, working tree clean");
        return Ok(false);
    }
    let refs: Vec<&git2::Commit> = parents.iter().collect();
    repo.commit(Some("HEAD"), &sig, &sig, msg, &tree, &refs)?;
    repo.cleanup_state()?;
    let _ = fs::remove_file(repo.path().join("MERGE_MODE"));
    Ok(true)
}

fn push(git: &Git, repo: &Repository, p: &Parsed) -> Result<bool, git2::Error> {
    let [name, spec] = p.words.as_slice() else { return Err(err("push: unsupported arguments")) };
    let force = p.has("--force");
    // `HEAD:refs/heads/x`: libgit2 wants a reference name as the source.
    let spec = match spec.split_once(':') {
        Some(("HEAD", dst)) => {
            let head = repo.head()?;
            let src = head.name()?.to_owned();
            format!("{}{src}:{dst}", if force { "+" } else { "" })
        }
        _ => format!("{}{spec}", if force { "+" } else { "" }),
    };
    let mut remote = repo.find_remote(name)?;
    let url = remote.url().unwrap_or_default().to_owned();
    let attempts = Cell::new(0);
    let rejected: Cell<Option<(String, String)>> = Cell::new(None);
    // What the server says on the side band (its hooks' output: why it refuses a push).
    let said = std::cell::RefCell::new(String::new());
    let mut cb = callbacks(git, &url, &attempts);
    cb.push_update_reference(|refname, status| {
        if let Some(s) = status {
            rejected.set(Some((refname.to_owned(), s.to_owned())));
        }
        Ok(())
    });
    cb.sideband_progress(|data| {
        let mut s = said.borrow_mut();
        // Enough for the server's reason; a server that talks on and on is cut off.
        if s.len() < 16 * 1024 {
            s.push_str(&String::from_utf8_lossy(data).replace('\r', "\n"));
        }
        true
    });
    let mut po = PushOptions::new();
    po.remote_callbacks(cb);
    po.proxy_options(proxy(git)?);
    remote.push(&[spec.as_str()], Some(&mut po))?;
    drop(po);
    if let Some((refname, status)) = rejected.take() {
        return Err(refused(&refname, &status, &said.borrow()));
    }
    // What `git push` does as well: the remote-tracking branch follows.
    if let Some(dst) = spec.split_once(':').map(|(_, d)| d)
        && let Some(branch) = dst.strip_prefix("refs/heads/")
        && let Ok(head) = repo.head().and_then(|h| h.peel_to_commit())
    {
        let _ = repo.reference(&format!("refs/remotes/{name}/{branch}"), head.id(), true, "push");
    }
    Ok(true)
}

/// The error for a reference the server did not update (`status`), in git's words: a branch that
/// moved on there is a non-fast-forward (the sync merges); anything else (a hook, push protection,
/// a protected branch) is `! [remote rejected]` with what the server said (`said`, its side-band
/// messages) as `remote:` lines, which the sync shows.
fn refused(refname: &str, status: &str, said: &str) -> git2::Error {
    let l = status.to_ascii_lowercase();
    if l.contains("non-fast-forward") || l.contains("non-fastforward") || l.contains("fetch first") {
        return git2::Error::new(
            ErrorCode::NotFastForward,
            ErrorClass::Reference,
            format!("rejected (fetch first): {refname}: {status}"),
        );
    }
    let mut msg = String::new();
    for line in said.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let _ = writeln!(msg, "remote: {line}");
    }
    let _ = write!(msg, "{REMOTE_REJECTED} {refname} ({status})");
    git2::Error::new(ErrorCode::GenericError, ErrorClass::Reference, msg)
}

/// How git marks a reference the server refused to update.
const REMOTE_REJECTED: &str = "! [remote rejected]";

/// `log --format= --raw --no-abbrev --no-renames -z <rev> --`: per commit (first parent, merges
/// left out like git does) `:<mode> <mode> <old> <new> <status>\0<path>\0`.
fn log_raw(repo: &Repository, p: &Parsed, out: &mut String) -> Result<bool, git2::Error> {
    let rev = p.words.first().copied().unwrap_or("HEAD");
    let start = repo.revparse_single(rev)?.peel(ObjectType::Commit)?.id();
    let mut walk = repo.revwalk()?;
    walk.push(start)?;
    for id in walk {
        let commit = repo.find_commit(id?)?;
        if commit.parent_count() > 1 {
            continue;
        }
        let tree = commit.tree()?;
        let parent = commit.parent(0).ok().map(|c| c.tree()).transpose()?;
        let d = repo.diff_tree_to_tree(parent.as_ref(), Some(&tree), None)?;
        for delta in d.deltas() {
            let (o, n) = (delta.old_file(), delta.new_file());
            let _ = write!(
                out,
                "\n:{:06o} {:06o} {} {} {}\0{}\0",
                u32::from(o.mode()),
                u32::from(n.mode()),
                o.id(),
                n.id(),
                status_letter(delta.status()),
                delta_path(&delta)
            );
        }
    }
    Ok(true)
}

/// Credentials (the token, once per operation: a refused token is not sent again and again)
/// and the certificate check of the network settings.
fn callbacks<'a>(git: &'a Git, url: &str, attempts: &'a Cell<u32>) -> RemoteCallbacks<'a> {
    let mut cb = RemoteCallbacks::new();
    let http = super::is_http(url);
    let token = git.token().filter(|_| git.send_token && http).map(str::to_owned);
    let user = git.token_user;
    cb.credentials(move |_url, _user, allowed| {
        let n = attempts.get();
        attempts.set(n + 1);
        match &token {
            Some(t) if n == 0 && allowed.contains(CredentialType::USER_PASS_PLAINTEXT) => {
                Cred::userpass_plaintext(user, t)
            }
            _ => Err(git2::Error::new(ErrorCode::Auth, ErrorClass::Http, "authentication failed")),
        }
    });
    let insecure = config(git, "http.sslVerify").is_some_and(|v| v.eq_ignore_ascii_case("false"));
    let pinned = config(git, "http.pinnedPubkey").is_some();
    cb.certificate_check(move |_cert, _host| {
        if pinned {
            return Err(git2::Error::new(
                ErrorCode::Certificate,
                ErrorClass::Ssl,
                "a pinned server key is not supported by the built-in git",
            ));
        }
        Ok(if insecure {
            CertificateCheckStatus::CertificateOk
        } else {
            CertificateCheckStatus::CertificatePassthrough
        })
    });
    cb
}

fn config<'a>(git: &'a Git, key: &str) -> Option<&'a str> {
    git.network.config.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str())
}

/// The proxy of the network settings (`https_proxy`/`http_proxy`; mode `system` on Android:
/// Android's proxy, `network::set_platform_proxy`), else none.
fn proxy(git: &Git) -> Result<ProxyOptions<'static>, git2::Error> {
    let mut po = ProxyOptions::new();
    if let Some(p) = proxy_url(git) {
        po.url(&p)?;
    }
    Ok(po)
}

/// The proxy URL [`proxy`] gives libgit2 for the remote of `git`; `None` = direct.
fn proxy_url(git: &Git) -> Option<String> {
    let env = |k: &str| git.network.env.iter().find(|(n, _)| n == k).and_then(|(_, v)| v.clone());
    env("https_proxy").or_else(|| env("http_proxy")).filter(|p| !p.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("arcalo-gitlib-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn git() -> Git {
        let mut g = Git::new(None, "");
        g.embedded = true;
        g
    }

    fn ok(g: &Git, dir: &Path, args: &[&str]) -> String {
        let out = run(g, Some(dir), args);
        assert!(out.ok, "{args:?}: {}", out.stderr);
        out.stdout
    }

    #[test]
    fn commands_answer_like_git() {
        let base = tmp("basic");
        let (bare, work) = (base.join("remote.git"), base.join("work"));
        Repository::init_bare(&bare).unwrap();
        fs::create_dir_all(&work).unwrap();
        let g = git();
        assert!(ok(&g, &work, &["--version"]).contains("libgit2"));
        ok(&g, &work, &["init", "-q"]);
        ok(&g, &work, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        assert_eq!(ok(&g, &work, &["symbolic-ref", "-q", "HEAD"]).trim(), "refs/heads/main");
        assert!(!run(&g, Some(&work), &["rev-parse", "--verify", "-q", "HEAD"]).ok);
        assert!(!run(&g, Some(&work), &["remote", "get-url", "origin"]).ok);
        ok(&g, &work, &["remote", "add", "origin", bare.to_str().unwrap()]);
        assert_eq!(ok(&g, &work, &["remote", "get-url", "origin"]).trim(), bare.to_str().unwrap());
        // Line ends as stored, as the sync sets them (`ensure_repo`): libgit2 reads the system
        // configuration (in tests one with `autocrlf=true`), and the working tree's own wins.
        ok(&g, &work, &["config", "core.autocrlf", "false"]);
        ok(&g, &work, &["config", "core.eol", "lf"]);
        assert_eq!(ok(&g, &work, &["config", "--local", "core.eol"]).trim(), "lf");

        fs::write(work.join("Notiz.md"), "Hallo\r\nWelt\r\n").unwrap();
        fs::write(work.join(".gitattributes"), "* text=auto\n").unwrap();
        ok(&g, &work, &["add", "-A"]);
        let staged = ok(&g, &work, &["diff", "--cached", "--name-only", "-z"]);
        assert_eq!(staged, ".gitattributes\0Notiz.md\0");
        ok(&g, &work, &["-c", "user.name=Tester", "-c", "user.email=t@example.com", "commit", "-q", "-m", "Eins"]);
        let head = ok(&g, &work, &["rev-parse", "--verify", "-q", "HEAD"]).trim().to_owned();
        assert_eq!(head.len(), 40);
        assert_eq!(ok(&g, &work, &["rev-parse", "--short", "HEAD"]).trim(), &head[..7]);
        // `text=auto` stores line ends as LF, like git.
        assert_eq!(ok(&g, &work, &["cat-file", "blob", "HEAD:Notiz.md"]), "Hallo\nWelt\n");
        assert!(!run(&g, Some(&work), &["show", "HEAD:Fehlt.md"]).ok);
        assert_eq!(ok(&g, &work, &["ls-tree", "-r", "--name-only", "-z", "HEAD"]), ".gitattributes\0Notiz.md\0");

        assert!(ok(&g, &work, &["ls-remote", "--heads", "origin", "refs/heads/main"]).is_empty());
        ok(&g, &work, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
        let remote = ok(&g, &work, &["ls-remote", "--heads", "origin", "refs/heads/main"]);
        assert_eq!(remote, format!("{head}\trefs/heads/main\n"));
        let listed = ok(&g, &work, &["ls-remote", "--heads", bare.to_str().unwrap()]);
        assert!(listed.contains("refs/heads/main"));

        // Deleted and renamed notes, as the mass-deletion guard counts them.
        fs::create_dir_all(work.join("Ordner")).unwrap();
        fs::rename(work.join("Notiz.md"), work.join("Ordner/Notiz.md")).unwrap();
        ok(&g, &work, &["add", "-A"]);
        let deleted = ok(&g, &work, &["diff", "--cached", "-M", "--name-only", "--diff-filter=D", "-z"]);
        assert_eq!(deleted, "", "a move is no deletion");
        let status = ok(&g, &work, &["diff", "--cached", "--name-status", "--no-renames", "-z", "HEAD"]);
        assert_eq!(status, "D\0Notiz.md\0A\0Ordner/Notiz.md\0");
        // With rename detection the move is one entry, old path first (git writes `R100`).
        let status = ok(&g, &work, &["diff", "--cached", "--name-status", "-M", "-z", "HEAD"]);
        assert_eq!(status, "R\0Notiz.md\0Ordner/Notiz.md\0");
        // `--raw` carries both object ids (the same blob for a plain move).
        let raw = ok(&g, &work, &["diff", "--cached", "--raw", "--no-abbrev", "-M", "-z", "HEAD"]);
        let id = ok(&g, &work, &["rev-parse", "-q", "--verify", ":Ordner/Notiz.md"]).trim().to_owned();
        assert_eq!(raw, format!(":100644 100644 {id} {id} R\0Notiz.md\0Ordner/Notiz.md\0"));
        assert_eq!(ok(&g, &work, &["rev-parse", "-q", "--verify", ":Ordner/Notiz.md"]).trim().len(), 40);
        ok(&g, &work, &["reset", "-q"]);
        assert_eq!(ok(&g, &work, &["diff", "--cached", "--name-only", "-z"]), "");

        // A path back to its committed state, and away.
        ok(&g, &work, &["checkout", "-q", "HEAD", "--", "Notiz.md"]);
        assert_eq!(fs::read_to_string(work.join("Notiz.md")).unwrap(), "Hallo\nWelt\n");
        ok(&g, &work, &["rm", "-q", "-f", "--ignore-unmatch", "--", "Notiz.md"]);
        assert!(!work.join("Notiz.md").exists());
        ok(&g, &work, &["reset", "-q", "--hard", "HEAD"]);
        assert!(work.join("Notiz.md").exists());

        // Commits folded into one (`fold_unpushed`): HEAD goes back, the index keeps the state.
        fs::write(work.join("Zwei.md"), "zwei\n").unwrap();
        ok(&g, &work, &["add", "-A"]);
        let staged = ok(&g, &work, &["diff", "--cached", "--name-only", "-z"]);
        assert!(staged.contains("Zwei.md\0"), "{staged}");
        ok(&g, &work, &["-c", "user.name=Tester", "-c", "user.email=t@example.com", "commit", "-q", "-m", "Zwei"]);
        assert_eq!(ok(&g, &work, &["rev-parse", "--verify", "-q", "HEAD^"]).trim(), head);
        assert_eq!(ok(&g, &work, &["diff", "--cached", "--name-only", "-z"]), "");
        ok(&g, &work, &["reset", "-q", "--soft", &head]);
        assert_eq!(ok(&g, &work, &["rev-parse", "--verify", "-q", "HEAD"]).trim(), head);
        assert_eq!(ok(&g, &work, &["diff", "--cached", "--name-only", "-z"]), staged);
        assert!(work.join("Zwei.md").exists());
        let _ = fs::remove_dir_all(&base);
    }

    /// A sync request of the phone (a companion) from `mirror` into `repo`.
    fn phone_sync(git: &Git, mirror: &Path, repo: &Path, url: &str) -> crate::Result<super::super::SyncOutcome> {
        let settings = super::super::GitSyncSettings { enabled: true, remote_url: url.into(), ..Default::default() };
        super::super::sync(
            git,
            &super::super::SyncRequest {
                repo,
                source: mirror,
                database: None,
                settings: &settings,
                host: "android",
                now: chrono::Local::now(),
                hold: &[],
                allow_deletions: false,
                settings_file: None,
                companion: true,
            },
        )
    }

    fn mirror_with(dir: &Path, notes: &[(&str, &str)]) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(crate::mirror::README_NAME), crate::mirror::MARKER).unwrap();
        for (name, text) in notes {
            let p = dir.join(name);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        }
    }

    /// The phone against a server like GitHub (HTTP, sign-in with the token): the first sync
    /// pushes, a second phone takes the notes over, both push again after the other one did.
    #[test]
    fn syncs_over_http_with_the_token() {
        let base = tmp("http");
        let root = base.join("srv");
        fs::create_dir_all(&root).unwrap();
        super::super::gitserve::bare(&root, "notes.git");
        let server = super::super::gitserve::GitServer::start(&root, Some("tok-123"));
        let url = server.url("notes.git");
        let g = git_for(Some("tok-123"), &url);

        // The connection test of the settings.
        let branches = g.ls_remote(&url).unwrap();
        assert!(branches.is_empty(), "{branches:?}");

        let (a, b) = (base.join("a"), base.join("b"));
        mirror_with(&a.join("mirror"), &[("Notiz.md", "vom Handy A\n")]);
        let first = phone_sync(&g, &a.join("mirror"), &a.join("repo"), &url).unwrap();
        assert!(first.committed && !first.fallback, "{first:?}");
        assert_eq!(g.ls_remote(&url).unwrap(), ["main"]);

        mirror_with(&b.join("mirror"), &[("Andere.md", "vom Handy B\n")]);
        let second = phone_sync(&g, &b.join("mirror"), &b.join("repo"), &url).unwrap();
        let got: Vec<&str> = second.remote_changes.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(got, ["Notiz.md"], "{second:?}");

        // A moves on, B too: B's push is refused, merged and pushed again.
        mirror_with(&a.join("mirror"), &[("Notiz.md", "vom Handy A, neu\n")]);
        phone_sync(&g, &a.join("mirror"), &a.join("repo"), &url).unwrap();
        mirror_with(&b.join("mirror"), &[("Andere.md", "vom Handy B, neu\n"), ("Notiz.md", "vom Handy A\n")]);
        let merged = phone_sync(&g, &b.join("mirror"), &b.join("repo"), &url).unwrap();
        assert!(!merged.fallback, "{merged:?}");
        assert_eq!(merged.remote_changes.iter().map(|c| c.path.as_str()).collect::<Vec<_>>(), ["Notiz.md"]);
        let out = std::process::Command::new("git")
            .args(["show", "main:Andere.md"])
            .current_dir(root.join("notes.git"))
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "vom Handy B, neu\n");

        // The token went only in the sign-in header, never into the repository's config.
        for repo in [a.join("repo"), b.join("repo")] {
            let config = fs::read_to_string(repo.join(".git/config")).unwrap();
            assert!(!config.contains("tok-123"), "{config}");
        }
        let seen = server.seen();
        assert!(seen.iter().any(|s| s.status == 200 && s.method == "POST"), "{seen:?}");
        assert!(seen.iter().filter(|s| s.status == 200).all(|s| s.authorization.is_some()), "{seen:?}");
        assert!(seen.iter().all(|s| !s.target.contains("tok-123")), "{seen:?}");
        drop(server);
        let _ = fs::remove_dir_all(&base);
    }

    /// A wrong or missing token: a sign-in error the user can act on, after one try (no loop
    /// of refused requests, which locks accounts on some servers).
    #[test]
    fn a_wrong_token_is_a_sign_in_error_after_one_try() {
        let base = tmp("http-auth");
        let root = base.join("srv");
        fs::create_dir_all(&root).unwrap();
        super::super::gitserve::bare(&root, "notes.git");
        let server = super::super::gitserve::GitServer::start(&root, Some("richtig"));
        let url = server.url("notes.git");
        for token in [Some("falsch"), None] {
            let before = server.refused();
            let err = git_for(token, &url).ls_remote(&url).unwrap_err().to_string();
            assert!(err.contains("Anmeldung") || err.contains("Sign-in"), "{token:?}: {err}");
            let refused = server.refused() - before;
            assert!((1..=2).contains(&refused), "{token:?}: {refused} refused requests");

            mirror_with(&base.join("mirror"), &[("Notiz.md", "x")]);
            let before = server.refused();
            let err = phone_sync(&git_for(token, &url), &base.join("mirror"), &base.join("repo"), &url).unwrap_err();
            let err = err.to_string();
            assert!(err.contains("Anmeldung") || err.contains("Sign-in"), "{token:?}: {err}");
            assert!(!err.contains("falsch"), "{err}");
            assert!(server.refused() - before <= 2, "{token:?}");
        }
        drop(server);
        let _ = fs::remove_dir_all(&base);
    }

    /// A server that cannot be reached and a repository that does not exist.
    #[test]
    fn unreachable_servers_and_missing_repositories_are_named() {
        let base = tmp("http-missing");
        let root = base.join("srv");
        fs::create_dir_all(&root).unwrap();
        let server = super::super::gitserve::GitServer::start(&root, None);
        let url = server.url("fehlt.git");
        let err = git_for(None, &url).ls_remote(&url).unwrap_err().to_string();
        assert!(err.contains("nicht erreichbar") || err.contains("not reachable"), "{err}");
        // A port nobody listens on.
        let closed = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let url = format!("http://127.0.0.1:{closed}/x.git");
        let err = git_for(None, &url).ls_remote(&url).unwrap_err().to_string();
        assert!(err.contains("nicht erreichbar") || err.contains("not reachable"), "{err}");
        // SSH: what to enter instead (the connection test and the sync).
        for ssh in ["git@github.com:me/notes.git", "ssh://git@github.com/me/notes.git"] {
            let err = git_for(None, ssh).ls_remote(ssh).unwrap_err().to_string();
            assert!(err.contains("HTTPS"), "{err}");
            mirror_with(&base.join("mirror"), &[("Notiz.md", "x")]);
            let err = phone_sync(&git_for(None, ssh), &base.join("mirror"), &base.join("repo"), ssh).unwrap_err();
            assert!(err.to_string().contains("HTTPS"), "{err}");
        }
        drop(server);
        let _ = fs::remove_dir_all(&base);
    }

    fn git_for(token: Option<&str>, url: &str) -> Git {
        let mut g = Git::new(token.map(str::to_owned), url);
        g.embedded = true;
        g
    }

    /// A push the server refuses (here its pre-receive hook, like GitHub's GH001 for a file over
    /// 100 MB) is not a server that moved on: the phone shows what the server said, commits no
    /// empty merges and pushes to no branch of its own.
    #[cfg(unix)]
    #[test]
    fn a_push_the_server_refuses_shows_the_servers_reason() {
        use std::os::unix::fs::PermissionsExt;
        let base = tmp("http-refused");
        let root = base.join("srv");
        fs::create_dir_all(&root).unwrap();
        let bare = super::super::gitserve::bare(&root, "notes.git");
        let server = super::super::gitserve::GitServer::start(&root, Some("tok"));
        let url = server.url("notes.git");
        let g = git_for(Some("tok"), &url);
        mirror_with(&base.join("mirror"), &[("Notiz.md", "eins\n")]);
        phone_sync(&g, &base.join("mirror"), &base.join("repo"), &url).unwrap();

        let hook = bare.join("hooks").join("pre-receive");
        fs::write(&hook, "#!/bin/sh\necho 'error: GH001: Large files detected.' >&2\nexit 1\n").unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        mirror_with(&base.join("mirror"), &[("Notiz.md", "zwei\n")]);
        for _ in 0..2 {
            let err = phone_sync(&g, &base.join("mirror"), &base.join("repo"), &url).unwrap_err().to_string();
            assert!(err.contains("GH001"), "{err}");
            assert!(err.contains("abgelehnt") || err.contains("refused"), "{err}");
            assert!(err.contains("hook declined"), "{err}");
        }
        let repo = Repository::open(base.join("repo")).unwrap();
        let mut walk = repo.revwalk().unwrap();
        walk.push_head().unwrap();
        let merges = walk.flatten().filter(|id| repo.find_commit(*id).unwrap().parent_count() > 1).count();
        assert_eq!(merges, 0, "no empty merge commits");
        let refs = std::process::Command::new("git")
            .args(["for-each-ref", "--format=%(refname)"])
            .current_dir(&bare)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&refs.stdout).trim(), "refs/heads/main", "no fallback branch");
        drop(server);
        let _ = fs::remove_dir_all(&base);
    }

    /// Only a status that says the server moved on is a non-fast-forward.
    #[test]
    fn push_statuses_are_told_apart() {
        for s in ["non-fast-forward", "fetch first"] {
            let e = refused("refs/heads/main", s, "");
            assert_eq!(e.code(), ErrorCode::NotFastForward, "{s}");
            assert!(describe(&e).contains("[rejected]"), "{}", describe(&e));
        }
        let e = refused("refs/heads/main", "pre-receive hook declined", "error: GH001: Large files detected.\n");
        assert_ne!(e.code(), ErrorCode::NotFastForward);
        let text = describe(&e);
        assert!(text.contains("! [remote rejected] refs/heads/main (pre-receive hook declined)"), "{text}");
        assert!(text.contains("remote: error: GH001"), "{text}");
    }

    /// The phone ended in the middle of a sync (swiped away, stopped by Android): its lock files
    /// are left over at once, not only after two minutes of failed syncs.
    #[test]
    fn locks_left_by_an_ended_app_are_removed_at_once() {
        let base = tmp("locks");
        let work = base.join("work");
        fs::create_dir_all(&work).unwrap();
        let g = git();
        ok(&g, &work, &["init", "-q"]);
        fs::write(work.join(".git/index.lock"), "").unwrap();
        let out = run(&g, Some(&work), &["add", "-A"]);
        assert!(!out.ok && out.stderr.contains("index.lock"), "{}", out.stderr);
        assert_eq!(g.stale_lock_age(), Duration::ZERO);
        assert_eq!(super::super::remove_stale_locks(&work, g.stale_lock_age()).len(), 1);
        ok(&g, &work, &["add", "-A"]);
        assert_eq!(Git::new(None, "").with_program("git").stale_lock_age(), super::super::DEFAULT_TIMEOUT);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn unknown_commands_and_missing_repositories_fail() {
        let base = tmp("fail");
        let g = git();
        let out = run(&g, Some(&base), &["gc"]);
        assert!(!out.ok && out.stderr.contains("not supported"), "{}", out.stderr);
        let out = run(&g, Some(&base), &["add", "-A"]);
        assert!(!out.ok && out.stderr.starts_with("fatal:") || out.stderr.starts_with("error:"), "{}", out.stderr);
        let _ = fs::remove_dir_all(&base);
    }

    /// 1.19: the phone's proxy (Android's, through mode `system` of the network settings) reaches
    /// libgit2: a fetch asks a local proxy for the remote; an excluded host goes direct.
    #[test]
    fn the_system_proxy_of_the_phone_reaches_libgit2() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for mut s in listener.incoming().flatten() {
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let _ = tx.send(String::from_utf8_lossy(&buf[..n]).lines().next().unwrap_or_default().to_owned());
                let _ = s.write_all(b"HTTP/1.1 502 Bad Gateway\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
            }
        });
        let android = crate::network::android_proxy(Some("127.0.0.1"), port as i32, "*.intern.test", None);
        let profile = crate::network::ProxyProfile::default();
        let with = |remote: &str| {
            let mut g = Git::new(None, remote).with_network(crate::network::git_network(
                &profile,
                None,
                remote,
                &android,
                None,
                &[],
            ));
            g.embedded = true;
            g
        };
        // HTTPS (the phone's remotes) goes through the proxy as a tunnel. (libgit2 1.9 connects to a
        // plain HTTP remote directly.)
        let remote = "https://git.example.test/notizen.git";
        let g = with(remote);
        assert_eq!(proxy_url(&g).as_deref(), Some(format!("http://127.0.0.1:{port}/").as_str()));
        let dir = tmp("proxy");
        let out = run(&g, Some(&dir), &["ls-remote", "--heads", remote]);
        assert!(!out.ok, "the proxy refuses");
        let asked = rx.recv_timeout(Duration::from_secs(20)).expect("libgit2 did not ask the proxy");
        assert!(asked.starts_with("CONNECT git.example.test:443"), "{asked}");
        // An excluded host: no proxy.
        assert_eq!(proxy_url(&with("https://git.intern.test/notizen.git")), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn user_certificates_are_added_to_the_bundle_once() {
        let pem = "junk\n-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\ntext\n-----BEGIN CERTIFICATE-----\nBBBB\n-----END CERTIFICATE-----";
        assert_eq!(
            certificates_only(pem),
            "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n-----BEGIN CERTIFICATE-----\nBBBB\n-----END CERTIFICATE-----\n"
        );
        assert_eq!(certificates_only("-----BEGIN CERTIFICATE-----\nCCCC"), "", "an unfinished block is dropped");
        // Without the bundle of `init_tls` (not on Android): nothing to add to.
        assert!(!set_user_certificates(pem).unwrap());
    }

    /// The extra CA of the network profile reaches the built-in git like the program: the
    /// certificates of the file `http.sslCAInfo` names.
    #[test]
    fn the_profiles_ca_reaches_the_built_in_git() {
        let dir = tmp("profile-ca");
        let file = dir.join("network-ca-bundle.pem");
        fs::write(&file, "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n").unwrap();
        let mut g = git();
        assert_eq!(profile_certificates(&g), "");
        g.network.config.push(("http.sslCAInfo".into(), file.display().to_string()));
        assert_eq!(profile_certificates(&g), "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n");
        // Without the bundle of `init_tls` (not on Android): nothing to add to.
        assert!(!set_profile_certificates(&g).unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    /// The bundle is replaced as a whole (a temporary file renamed over it), never written in
    /// place while a connection may read it.
    #[test]
    fn the_bundle_is_replaced_as_a_whole() {
        let dir = tmp("ca-bundle");
        let file = dir.join("git-ca.pem");
        replace_file(&file, "alt\n").unwrap();
        replace_file(&file, "neu\n").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "neu\n");
        let names: Vec<String> =
            fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["git-ca.pem"], "no temporary file is left");
        let _ = fs::remove_dir_all(&dir);
    }
}
