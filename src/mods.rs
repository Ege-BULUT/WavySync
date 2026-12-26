//! Changes made to Wave Terminal itself. Each modification has its own folder with two things in it:
//! ready packages, installed as they are on a computer of the same system, and `REPLICATE.md` plus the
//! source, the steps to do the same on any other system.
//!
//! ```text
//! <WavySync home>/mods/<id>/     in a profile: <profile>/mods/<id>/
//!   mod.json                     name, what it does, one package per system
//!   REPLICATE.md                 how it was done, and how to do it on each other system
//!   source.patch, ...            anything the steps refer to
//!   packages/<system>/           the files a package puts into Wave
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::app;
use crate::repo;
use crate::wave::{self, Files};

pub const STEPS: &str = "REPLICATE.md";
const META: &str = "mod.json";
/// Wave's resources folder, wherever this system keeps it.
const RES: &str = "{RES}";
/// GitHub refuses files over 100 MB.
const FILE_LIMIT: u64 = 95 * 1024 * 1024;

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Mod {
    pub id: String,
    pub name: String,
    pub about: String,
    /// When it was last recorded; the newer one wins when two computers have it.
    pub updated: u64,
    /// By system, `macos-aarch64` or `windows-x86_64`; `any` fits every system.
    pub packages: BTreeMap<String, Package>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Package {
    /// The Wave version the files belong to.
    pub wave: String,
    pub updated: u64,
    pub files: Vec<Put>,
    /// Keys to set in Wave's settings.json.
    pub settings: Map<String, Value>,
    /// Shell lines run in the package's folder once the files are in.
    pub run: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Put {
    /// File in the package's folder.
    pub from: String,
    /// Where it goes in Wave's folder. `{RES}/app.asar/x` is the file `x` packed inside app.asar.
    pub to: String,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    /// In this Wave already.
    Installed,
    /// A package for this system and this Wave version is here.
    Ready,
    /// No package fits, for this reason (English, Turkish): the steps are the way.
    Steps(String, String),
}

/// One line of the list: a modification this computer or a profile in the repo has.
#[derive(Clone, Debug)]
pub struct Row {
    pub m: Mod,
    pub dir: PathBuf,
    pub state: State,
    pub can_remove: bool,
}

pub fn system() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

pub fn store() -> PathBuf {
    app::dir().join("mods")
}

fn read(dir: &Path) -> Option<Mod> {
    let m: Mod = serde_json::from_slice(&fs::read(dir.join(META)).ok()?).ok()?;
    // The folder name is what every path is built from, so it is the only id that counts.
    (valid_id(&m.id) && dir.file_name().is_some_and(|n| n.to_string_lossy() == m.id)).then_some(m)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// A relative path that stays inside the folder it is joined to.
fn inside(p: &str) -> bool {
    !p.is_empty() && !p.contains(['\\', ':']) && Path::new(p).components().all(|c| matches!(c, Component::Normal(_)))
}

fn list(dir: &Path) -> Vec<(PathBuf, Mod)> {
    let mut out: Vec<_> =
        fs::read_dir(dir).into_iter().flatten().flatten().filter_map(|e| read(&e.path()).map(|m| (e.path(), m))).collect();
    out.sort_by(|a, b| a.1.id.cmp(&b.1.id));
    out
}

/// Every modification this computer or a profile in the repo has. For each, the copy with a package for
/// this system comes first, then the newest.
pub fn rows(repo_dir: &Path) -> Vec<Row> {
    let mut all = list(&store());
    for e in fs::read_dir(repo_dir).into_iter().flatten().flatten() {
        all.extend(list(&e.path().join("mods")));
    }
    let mut best: BTreeMap<String, (PathBuf, Mod)> = BTreeMap::new();
    let rank = |m: &Mod| (package(m).map(|p| p.updated), m.updated);
    for (dir, m) in all {
        if best.get(&m.id).is_none_or(|(_, b)| rank(&m) > rank(b)) {
            best.insert(m.id.clone(), (dir, m));
        }
    }
    let w = Wave::find();
    best.into_values()
        .map(|(dir, m)| Row { state: state(&m, w.as_ref()), can_remove: originals(&m, w.as_ref()).is_some_and(|d| d.exists()), dir, m })
        .collect()
}

/// The package this computer would install.
pub fn package(m: &Mod) -> Option<&Package> {
    m.packages.get(&system()).or_else(|| m.packages.get("any"))
}

fn package_dir(dir: &Path, m: &Mod) -> PathBuf {
    let sys = system();
    dir.join("packages").join(if m.packages.contains_key(&sys) { sys } else { "any".into() })
}

fn state(m: &Mod, w: Option<&Wave>) -> State {
    let Some(p) = package(m) else {
        return State::Steps(format!("no package for {}", system()), format!("{} için paket yok", system()));
    };
    let Some(w) = w else { return State::Steps("Wave is not installed here".into(), "Wave burada kurulu değil".into()) };
    if p.wave != w.version {
        return State::Steps(
            format!("made for Wave {}, this is {}", p.wave, w.version),
            format!("Wave {} için hazırlanmış, buradaki {}", p.wave, w.version),
        );
    }
    if missing(p, w).is_empty() && settings_match(p) { State::Installed } else { State::Ready }
}

// Wave's own files -----------------------------------------------------------------------------

pub struct Wave {
    pub root: PathBuf,
    pub version: String,
    asar: Option<Asar>,
}

fn res_dir(root: &Path) -> PathBuf {
    root.join(if cfg!(target_os = "macos") { "Contents/Resources" } else { "resources" })
}

impl Wave {
    /// WAVYSYNC_WAVE points at another copy of Wave (tests).
    pub fn find() -> Option<Wave> {
        let roots: Vec<PathBuf> = if let Some(p) = std::env::var_os("WAVYSYNC_WAVE") {
            vec![p.into()]
        } else if cfg!(target_os = "macos") {
            vec!["/Applications/Wave.app".into(), wave::home().join("Applications/Wave.app")]
        } else if cfg!(windows) {
            let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_default().join("Programs");
            let all = std::env::var_os("ProgramFiles").map(PathBuf::from).unwrap_or_default();
            vec![local.join("waveterm"), local.join("Wave"), all.join("Wave"), all.join("waveterm")]
        } else {
            vec!["/opt/Wave".into(), "/usr/lib/waveterm".into()]
        };
        roots.into_iter().find_map(Wave::at)
    }

    fn at(root: PathBuf) -> Option<Wave> {
        let asar = Asar::open(&res_dir(&root).join("app.asar")).ok()?;
        let pkg: Value = serde_json::from_slice(&asar.read("package.json")?).ok()?;
        Some(Wave { version: pkg["version"].as_str()?.to_string(), root, asar: Some(asar) })
    }

    /// What a `to` names: a file on disk, or the path of a file packed in app.asar.
    fn target(&self, to: &str) -> Target {
        let rel = to.strip_prefix(RES).map(|r| r.trim_start_matches('/'));
        if let Some(inner) = rel.and_then(|r| r.strip_prefix("app.asar/")) {
            return Target::Packed(inner.to_string());
        }
        Target::Disk(match rel {
            Some(r) => res_dir(&self.root).join(r),
            None => self.root.join(to),
        })
    }

    fn current(&self, to: &str) -> Option<Vec<u8>> {
        match self.target(to) {
            Target::Disk(p) => fs::read(p).ok(),
            Target::Packed(p) => self.asar.as_ref()?.read(&p),
        }
    }
}

enum Target {
    Disk(PathBuf),
    Packed(String),
}

fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// The files of a package this Wave does not have yet.
fn missing<'a>(p: &'a Package, w: &Wave) -> Vec<&'a Put> {
    p.files.iter().filter(|f| w.current(&f.to).map(|b| sha(&b)) != Some(f.sha256.to_lowercase())).collect()
}

/// Electron's archive: a JSON index of the files, then their bytes one after another.
struct Asar {
    index: Value,
    /// Everything after the index; offsets in the index count from here.
    data: Vec<u8>,
}

impl Asar {
    fn open(path: &Path) -> Result<Asar, String> {
        let mut b = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let n = |i: usize| b.get(i..i + 4).map(|s| u32::from_le_bytes(s.try_into().unwrap()) as usize);
        let (Some(4), Some(size), Some(len)) = (n(0), n(4), n(12)) else { return Err("app.asar: unknown format".into()) };
        let index = b.get(16..16 + len).and_then(|s| serde_json::from_slice(s).ok()).ok_or("app.asar: unreadable index")?;
        if b.len() < 8 + size {
            return Err("app.asar: cut short".into());
        }
        Ok(Asar { index, data: b.split_off(8 + size) })
    }

    fn read(&self, path: &str) -> Option<Vec<u8>> {
        let e = path.split('/').try_fold(&self.index, |v, part| v.get("files")?.get(part))?;
        let at: usize = e["offset"].as_str()?.parse().ok()?;
        self.data.get(at..at.checked_add(e["size"].as_u64()? as usize)?).map(<[u8]>::to_vec)
    }

    /// The new bytes go to the end and the index points at them; the old ones stay behind, unused.
    fn put(&mut self, path: &str, bytes: &[u8]) {
        const BLOCK: usize = 4 * 1024 * 1024;
        let entry = json!({ "size": bytes.len(), "offset": self.data.len().to_string(), "integrity": {
            "algorithm": "SHA256", "hash": sha(bytes), "blockSize": BLOCK,
            "blocks": bytes.chunks(BLOCK).map(sha).collect::<Vec<_>>() } });
        let slot = path.split('/').fold(&mut self.index, |v, part| &mut v["files"][part]);
        *slot = entry;
        self.data.extend_from_slice(bytes);
    }

    fn bytes(&self) -> Vec<u8> {
        let text = self.index.to_string().into_bytes();
        let padded = text.len().next_multiple_of(4);
        let mut out = Vec::with_capacity(16 + padded + self.data.len());
        for n in [4, padded + 8, padded + 4, text.len()] {
            out.extend((n as u32).to_le_bytes());
        }
        out.extend(&text);
        out.resize(16 + padded, 0);
        out.extend(&self.data);
        out
    }
}

// Installing and removing ----------------------------------------------------------------------

/// Where the official files a package replaced are kept, so the modification can be taken out again.
fn originals(m: &Mod, w: Option<&Wave>) -> Option<PathBuf> {
    Some(app::dir().join("originals").join(&w?.version).join(&m.id))
}

fn settings_path() -> PathBuf {
    wave::paths().config.join("settings.json")
}

fn read_settings() -> Result<Map<String, Value>, String> {
    match fs::read(settings_path()) {
        Ok(b) => serde_json::from_slice(&b).map_err(|e| format!("Wave's settings.json can't be read, nothing was changed: {e}")),
        Err(_) => Ok(Map::new()),
    }
}

fn settings_match(p: &Package) -> bool {
    let have = read_settings().unwrap_or_default();
    p.settings.iter().all(|(k, v)| have.get(k) == Some(v))
}

/// Sets the keys; a null takes the key out.
fn write_settings(new: &Map<String, Value>) -> Result<(), String> {
    if new.is_empty() {
        return Ok(());
    }
    let mut have = read_settings()?;
    for (k, v) in new {
        if v.is_null() { have.remove(k) } else { have.insert(k.clone(), v.clone()) };
    }
    let path = settings_path();
    fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
    replace(&path, &serde_json::to_vec_pretty(&have).unwrap())
}

/// Writes next to the file first, so a full disk or a crash never leaves half a file in its place.
fn replace(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let err = |e: std::io::Error| format!("{}: {e}", path.display());
    let tmp = path.with_file_name(format!("{}.wavysync", path.file_name().unwrap_or_default().to_string_lossy()));
    fs::create_dir_all(path.parent().unwrap()).map_err(err)?;
    fs::write(&tmp, bytes).map_err(err)?;
    if let Ok(m) = fs::metadata(path) {
        let _ = fs::set_permissions(&tmp, m.permissions());
    }
    // Windows keeps a program's file locked for a moment after it has quit.
    let mut tries = if cfg!(windows) { 40 } else { 0 };
    loop {
        match fs::rename(&tmp, path) {
            Err(_) if tries > 0 => {
                tries -= 1;
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                return Err(err(e));
            }
            Ok(()) => return Ok(()),
        }
    }
}

/// Writes `files` into Wave, all of them or none. Wave must be closed.
fn write_into(w: &mut Wave, files: &[(String, Vec<u8>)]) -> Result<(), String> {
    let real = w.root.clone();
    let mac = cfg!(target_os = "macos");
    if mac {
        // An app bundle is one signed whole: change a copy, sign it, then put it in the real one's place.
        w.root = real.with_extension("app.new");
        let _ = fs::remove_dir_all(&w.root);
        tool("cp", &["-Rcp", &real.to_string_lossy(), &w.root.to_string_lossy()])?;
    }
    let mut undo: Vec<(PathBuf, Option<Vec<u8>>)> = Vec::new();
    let mut write = |path: PathBuf, bytes: &[u8]| {
        undo.push((path.clone(), fs::read(&path).ok()));
        replace(&path, bytes)
    };
    let mut res = Ok(());
    let mut packed = false;
    for (to, bytes) in files {
        match w.target(to) {
            Target::Disk(p) => res = res.and_then(|_| write(p, bytes)),
            Target::Packed(p) => {
                if let Some(a) = &mut w.asar {
                    a.put(&p, bytes);
                    packed = true;
                }
            }
        }
    }
    if let (true, Some(a)) = (packed, &w.asar) {
        res = res.and_then(|_| write(res_dir(&w.root).join("app.asar"), &a.bytes()));
    }
    if mac {
        res = res.and_then(|_| sign_and_swap(&w.root, &real));
        let _ = fs::remove_dir_all(&w.root);
        w.root = real;
    } else if res.is_err() {
        for (path, old) in undo.into_iter().rev() {
            let _ = match old {
                Some(b) => replace(&path, &b),
                None => fs::remove_file(&path).map_err(|e| e.to_string()),
            };
        }
    }
    res
}

fn sign_and_swap(new: &Path, real: &Path) -> Result<(), String> {
    tool("codesign", &["--force", "--sign", "-", "--preserve-metadata=entitlements,flags,runtime", &new.to_string_lossy()])?;
    // The download mark would make macOS judge the changed copy as a fresh, unknown download.
    let _ = tool("xattr", &["-dr", "com.apple.quarantine", &new.to_string_lossy()]);
    let old = real.with_extension("app.old");
    let _ = fs::remove_dir_all(&old);
    let blocked = |e: std::io::Error| {
        format!("{}: {e}. If macOS blocked it, allow WavySync in System Settings > Privacy & Security > App Management", real.display())
    };
    fs::rename(real, &old).map_err(blocked)?;
    if let Err(e) = fs::rename(new, real) {
        let _ = fs::rename(&old, real);
        return Err(blocked(e));
    }
    let _ = fs::remove_dir_all(&old);
    Ok(())
}

fn tool(cmd: &str, args: &[&str]) -> Result<(), String> {
    let o = Command::new(cmd).args(args).output().map_err(|e| format!("{cmd}: {e}"))?;
    if o.status.success() {
        return Ok(());
    }
    Err(format!("{cmd}: {}", String::from_utf8_lossy(&o.stderr).lines().last().unwrap_or("failed")))
}

/// Puts a ready package into this Wave. Wave must be closed.
fn put_in(dir: &Path, m: &Mod) -> Result<(), String> {
    let mut w = Wave::find().ok_or("Wave is not installed here")?;
    let p = package(m).ok_or_else(|| format!("no package for {}", system()))?;
    if p.wave != w.version {
        return Err(format!("made for Wave {}, this is {}", p.wave, w.version));
    }
    let pdir = package_dir(dir, m);
    let mut files = Vec::new();
    for f in missing(p, &w) {
        if !inside(&f.from) || !inside(&f.to) {
            return Err(format!("bad path in {META}: {} to {}", f.from, f.to));
        }
        let bytes = fs::read(pdir.join(&f.from)).map_err(|e| format!("{}: {e}", f.from))?;
        if sha(&bytes) != f.sha256.to_lowercase() {
            return Err(format!("{} is damaged: its checksum is wrong", f.from));
        }
        let now = w.current(&f.to);
        if let Some(other) = now.as_deref().and_then(|b| owner_of(&f.to, &sha(b), &m.id)) {
            return Err(format!("\"{other}\" changed the same file ({}). They need one package built together", f.to));
        }
        files.push((f.to.clone(), bytes, now));
    }
    read_settings()?;
    let keep = originals(m, Some(&w)).unwrap();
    if !keep.exists() && !files.is_empty() {
        // Built aside and renamed, so a half-made backup is never taken for a whole one.
        let tmp = keep.with_extension("part");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
        let mut index = Map::new();
        for (i, (to, _, old)) in files.iter().enumerate() {
            if let Some(b) = old {
                fs::write(tmp.join(i.to_string()), b).map_err(|e| e.to_string())?;
                index.insert(to.clone(), Value::from(i));
            }
        }
        let had = read_settings()?;
        let settings: Map<String, Value> = p.settings.keys().map(|k| (k.clone(), had.get(k).cloned().unwrap_or(Value::Null))).collect();
        fs::write(tmp.join("index.json"), json!({ "files": index, "settings": settings }).to_string()).map_err(|e| e.to_string())?;
        fs::rename(&tmp, &keep).map_err(|e| e.to_string())?;
    }
    if !files.is_empty() {
        write_into(&mut w, &files.into_iter().map(|(to, b, _)| (to, b)).collect::<Vec<_>>())?;
    }
    write_settings(&p.settings)?;
    p.run.iter().try_for_each(|line| crate::ext::run(Some(&pdir), line))
}

/// The name of another modification whose file is the one in Wave now.
fn owner_of(to: &str, hash: &str, not: &str) -> Option<String> {
    list(&store())
        .into_iter()
        .filter(|(_, m)| m.id != not)
        .find(|(_, m)| package(m).is_some_and(|p| p.files.iter().any(|f| f.to == to && f.sha256.eq_ignore_ascii_case(hash))))
        .map(|(_, m)| m.name)
}

fn take_out(m: &Mod) -> Result<(), String> {
    let mut w = Wave::find().ok_or("Wave is not installed here")?;
    let keep = originals(m, Some(&w)).unwrap();
    let index: Value = fs::read(keep.join("index.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or("the official files were not kept on this computer; installing Wave again brings them back")?;
    let mut files = Vec::new();
    for (to, i) in index["files"].as_object().into_iter().flatten() {
        files.push((to.clone(), fs::read(keep.join(i.to_string())).map_err(|e| e.to_string())?));
    }
    write_into(&mut w, &files)?;
    let mut settings = index["settings"].as_object().cloned().unwrap_or_default();
    // A key another installed modification also sets stays, and that one now remembers what it was before.
    for (_, other) in list(&store()).into_iter().filter(|(_, o)| o.id != m.id && state(o, Some(&w)) == State::Installed) {
        let (Some(p), Some(kept)) = (package(&other), originals(&other, Some(&w)).map(|d| d.join("index.json"))) else { continue };
        let Some(mut theirs) = fs::read(&kept).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { continue };
        for k in p.settings.keys() {
            if let Some(v) = settings.remove(k) {
                theirs["settings"][k] = v;
            }
        }
        replace(&kept, theirs.to_string().as_bytes())?;
    }
    write_settings(&settings)?;
    fs::remove_dir_all(&keep).map_err(|e| e.to_string())
}

/// Closes Wave around `f` when it is open, and opens it again whatever `f` returned.
fn with_wave_closed<T>(f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    // A copy named by WAVYSYNC_WAVE is not the Wave that is running.
    let was = std::env::var_os("WAVYSYNC_WAVE").is_none() && wave::wave_running();
    if was {
        if std::env::var("TERM_PROGRAM").is_ok_and(|t| t == "waveterm") {
            return Err("this closes Wave, and with it the terminal you are in: use the WavySync window or another terminal".into());
        }
        wave::quit_wave()?;
    }
    let r = f();
    if was {
        wave::launch_wave();
    }
    r
}

pub fn install(dir: &Path) -> Result<String, String> {
    let (home, m) = adopt(dir)?;
    match state(&m, Wave::find().as_ref()) {
        State::Installed => Ok(format!("{}: already installed", m.name)),
        State::Ready => with_wave_closed(|| put_in(&home, &m)).map(|_| format!("{}: installed", m.name)),
        State::Steps(why, _) => Err(format!("{}: {why}. The steps: {}", m.name, home.join(STEPS).display())),
    }
}

pub fn remove(m: &Mod) -> Result<String, String> {
    with_wave_closed(|| take_out(m)).map(|_| format!("{}: removed", m.name))
}

/// Will applying this profile's modifications change files in Wave? Then Wave has to close.
pub fn pending(profile: &Path, on: &BTreeMap<String, bool>) -> bool {
    let w = Wave::find();
    list(&profile.join("mods")).iter().any(|(_, m)| on.get(&m.id).copied().unwrap_or(true) && state(m, w.as_ref()) == State::Ready)
}

/// The modifications of a profile: installs what has a package for this computer, and says where the steps
/// are for the rest. Wave must be closed when `pending` said so.
pub fn apply(profile: &Path, on: &BTreeMap<String, bool>) -> Vec<String> {
    let mut out = Vec::new();
    for (dir, m) in list(&profile.join("mods")) {
        if !on.get(&m.id).copied().unwrap_or(true) {
            continue;
        }
        out.push(match adopt(&dir).and_then(|(home, m)| match state(&m, Wave::find().as_ref()) {
            State::Installed => Ok("already installed".to_string()),
            State::Ready => put_in(&home, &m).map(|_| "installed".into()),
            State::Steps(why, _) => Ok(format!("{why}, steps in {}", home.join(STEPS).display())),
        }) {
            Ok(s) => format!("{} · {s}", m.name),
            Err(e) => format!("{} · FAILED {e}", m.name),
        });
    }
    out
}

// Recording and carrying -----------------------------------------------------------------------

/// Brings a modification's folder into this computer's store and returns it from there. Packages for
/// other systems that are already in the store stay; for the same system the newer one wins.
fn adopt(dir: &Path) -> Result<(PathBuf, Mod), String> {
    let new = read(dir).ok_or_else(|| format!("no usable {META} in {}", dir.display()))?;
    let home = store().join(&new.id);
    if dir == home {
        return Ok((home, new));
    }
    let old = read(&home);
    let newer = old.as_ref().is_none_or(|o| new.updated >= o.updated);
    let mut out = if newer { new.clone() } else { old.clone().unwrap() };
    let mut take: BTreeSet<String> = BTreeSet::new();
    for sys in new.packages.keys().chain(old.iter().flat_map(|o| o.packages.keys())) {
        let (n, o) = (new.packages.get(sys), old.as_ref().and_then(|o| o.packages.get(sys)));
        let fresh = o.is_none_or(|o| n.is_some_and(|n| n.updated > o.updated));
        out.packages.insert(sys.clone(), if fresh { n } else { o }.unwrap().clone());
        if fresh {
            take.insert(sys.clone());
        }
    }
    let mut files = Vec::new();
    walk(dir, dir, &mut files);
    for sys in &take {
        let _ = fs::remove_dir_all(home.join("packages").join(sys));
    }
    for rel in files.iter().filter(|r| *r != META) {
        let wanted = match rel.strip_prefix("packages/").and_then(|r| r.split('/').next()) {
            Some(sys) => take.contains(sys),
            None => newer,
        };
        if wanted {
            let to = home.join(rel);
            fs::create_dir_all(to.parent().unwrap()).map_err(|e| e.to_string())?;
            fs::copy(dir.join(rel), to).map_err(|e| format!("{rel}: {e}"))?;
        }
    }
    fs::create_dir_all(&home).map_err(|e| e.to_string())?;
    replace(&home.join(META), &serde_json::to_vec_pretty(&out).unwrap())?;
    Ok((home, out))
}

/// Records the modification in `dir`: checks it has both halves, fills in checksums and dates, and puts
/// it in the store that Push carries.
pub fn add(dir: &Path) -> Result<String, String> {
    let mut m: Mod = serde_json::from_slice(&fs::read(dir.join(META)).map_err(|e| format!("{META}: {e}"))?)
        .map_err(|e| format!("{META}: {e}"))?;
    if !valid_id(&m.id) || m.name.trim().is_empty() {
        return Err(format!("{META} needs an id (letters, digits, - and _) and a name"));
    }
    if fs::read_to_string(dir.join(STEPS)).map(|t| t.trim().len()).unwrap_or(0) < 200 {
        return Err(format!("{STEPS} is missing or too short: it is all a computer with another system gets"));
    }
    m.updated = repo::now();
    if m.packages.is_empty() {
        return Err(format!("{META} has no package for this system ({})", system()));
    }
    let old = read(&store().join(&m.id));
    for (sys, p) in &mut m.packages {
        if p.wave.is_empty() {
            p.wave = Wave::find().ok_or("Wave is not installed here, so the package needs its \"wave\" version")?.version;
        }
        for f in &mut p.files {
            if !inside(&f.from) || !inside(&f.to) {
                return Err(format!("bad path: {} to {}", f.from, f.to));
            }
            let b = fs::read(dir.join("packages").join(sys).join(&f.from)).map_err(|e| format!("packages/{sys}/{}: {e}", f.from))?;
            f.sha256 = sha(&b);
        }
        // A package that did not change keeps its date, so it never beats a newer one from another computer.
        let same = old.as_ref().and_then(|o| o.packages.get(sys)).filter(|o| Package { updated: o.updated, ..p.clone() } == **o);
        p.updated = same.map(|o| o.updated).unwrap_or(m.updated);
    }
    let mut files = Vec::new();
    walk(dir, dir, &mut files);
    if let Some(big) = files.iter().find(|r| fs::metadata(dir.join(r)).is_ok_and(|m| m.len() > FILE_LIMIT)) {
        return Err(format!("{big} is over 95 MB and GitHub won't take it"));
    }
    // A folder named after the id, which is how every other place reads it.
    let staged = app::dir().join("adding").join(&m.id);
    let _ = fs::remove_dir_all(&staged);
    for rel in &files {
        let to = staged.join(rel);
        fs::create_dir_all(to.parent().unwrap()).map_err(|e| e.to_string())?;
        fs::copy(dir.join(rel), to).map_err(|e| format!("{rel}: {e}"))?;
    }
    fs::write(staged.join(META), serde_json::to_vec_pretty(&m).unwrap()).map_err(|e| e.to_string())?;
    let r = adopt(&staged);
    let _ = fs::remove_dir_all(app::dir().join("adding"));
    let (home, m) = r?;
    Ok(format!("{}: recorded in {} ({})", m.name, home.display(), m.packages.keys().cloned().collect::<Vec<_>>().join(", ")))
}

/// Every file under `dir`, hidden ones too, relative to `base`.
pub fn walk(dir: &Path, base: &Path, out: &mut Vec<String>) {
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if e.file_name() == ".DS_Store" {
            continue;
        }
        if p.is_dir() {
            walk(&p, base, out);
        } else {
            out.push(wave::rel_str(p.strip_prefix(base).unwrap()));
        }
    }
}

/// The picked modifications as profile files.
// ponytail: read whole on every check, about 40 MB for two of them; keep a stamp per folder if they grow.
pub fn export(on: &BTreeMap<String, bool>) -> Files {
    let mut out = Files::new();
    for (dir, m) in list(&store()) {
        if on.get(&m.id).copied().unwrap_or(true) {
            let mut files = Vec::new();
            walk(&dir, &dir, &mut files);
            out.extend(files.into_iter().filter_map(|r| fs::read(dir.join(&r)).ok().map(|b| (format!("mods/{}/{r}", m.id), b))));
        }
    }
    out
}

/// What to tell an AI agent on this computer so it does the modification from its steps.
pub fn prompt(dir: &Path, turkish: bool) -> String {
    let steps = dir.join(STEPS);
    let (path, sys) = (steps.display(), system());
    if turkish {
        format!("{path} dosyasını oku ve oradaki Wave Terminal modifikasyonunu bu bilgisayarda ({sys}) adım adım uygula. Çalıştığını doğruladıktan sonra dosyanın sonunda anlatıldığı gibi `wavysync --mod-add` ile bu sistemin paketini kaydet.")
    } else {
        format!("Read {path} and make the Wave Terminal modification it describes on this computer ({sys}), step by step. Once you have seen it work, record this system's package with `wavysync --mod-add` as the end of the file says.")
    }
}

/// The folder a row's steps are read from: the store, so it stays when the repo's copy is refreshed.
pub fn keep(r: &Row) -> Result<PathBuf, String> {
    adopt(&r.dir).map(|(home, _)| home)
}

/// Opens a file or folder with whatever this system opens it with.
pub fn show(path: &Path) {
    let _ = if cfg!(target_os = "macos") {
        // -t: the text editor, whatever a .md file is tied to here.
        Command::new("open").arg("-t").arg(path).spawn()
    } else if cfg!(windows) {
        Command::new("notepad").arg(path).spawn()
    } else {
        Command::new("xdg-open").arg(path).spawn()
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asar(files: &[(&str, &[u8])]) -> Asar {
        let mut a = Asar { index: json!({ "files": {} }), data: Vec::new() };
        files.iter().for_each(|(p, b)| a.put(p, b));
        a
    }

    #[test]
    fn asar_round_trips_and_takes_new_files() {
        let d = std::env::temp_dir().join(format!("wavysync-asar-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let p = d.join("app.asar");
        fs::write(&p, asar(&[("package.json", b"{}"), ("dist/a.js", b"old"), ("dist/b.js", b"same")]).bytes()).unwrap();
        let mut a = Asar::open(&p).unwrap();
        a.put("dist/a.js", b"newer");
        a.put("dist/deep/c.js", b"added");
        fs::write(&p, a.bytes()).unwrap();
        let a = Asar::open(&p).unwrap();
        assert_eq!(a.read("dist/a.js").unwrap(), b"newer");
        assert_eq!(a.read("dist/b.js").unwrap(), b"same");
        assert_eq!(a.read("dist/deep/c.js").unwrap(), b"added");
        assert_eq!(a.read("dist/none.js"), None);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn paths_stay_inside() {
        for bad in ["", "/etc/passwd", "../x", "a/../../x", "C:\\x", "C:/x", "a\\..\\x"] {
            assert!(!inside(bad), "{bad}");
        }
        assert!(inside("{RES}/app.asar/dist/index.html") && inside("wavesrv.arm64"));
        assert!(!valid_id("../x") && !valid_id("") && valid_id("resume-ai_2"));
    }

    /// The whole trip on a made-up Wave: record, carry to another computer's store, install, take out.
    #[test]
    fn record_install_and_remove() {
        let root = std::env::temp_dir().join(format!("wavysync-mods-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let w = root.join("Wave.app");
        let res = res_dir(&w);
        fs::create_dir_all(res.join("bin")).unwrap();
        fs::write(res.join("bin/server"), b"official").unwrap();
        fs::write(res.join("app.asar"), asar(&[("package.json", br#"{"version":"1.2.3"}"#), ("index.html", b"old page")]).bytes()).unwrap();
        if cfg!(target_os = "macos") {
            // codesign needs a real bundle.
            fs::create_dir_all(w.join("Contents/MacOS")).unwrap();
            fs::copy("/usr/bin/true", w.join("Contents/MacOS/Wave")).unwrap();
            fs::write(w.join("Contents/Info.plist"), "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>CFBundleExecutable</key><string>Wave</string><key>CFBundleIdentifier</key><string>test.wave</string></dict></plist>").unwrap();
            tool("codesign", &["--force", "--sign", "-", &w.to_string_lossy()]).unwrap();
        }
        // SAFETY: no other test reads these.
        unsafe {
            std::env::set_var("WAVYSYNC_HOME", root.join("home"));
            std::env::set_var("WAVYSYNC_WAVE", &w);
            std::env::set_var("WAVETERM_HOME", root.join("none"));
            std::env::set_var("WAVETERM_CONFIG_HOME", root.join("config"));
        }
        fs::create_dir_all(root.join("config")).unwrap();
        fs::write(root.join("config/settings.json"), r#"{"term:fontsize":13,"auto":true}"#).unwrap();

        let src = root.join("work");
        fs::create_dir_all(src.join("packages").join(system())).unwrap();
        fs::write(src.join("packages").join(system()).join("server"), b"changed").unwrap();
        fs::write(src.join("packages").join(system()).join("page"), b"new page").unwrap();
        fs::write(src.join(META), json!({ "id": "demo", "name": "Demo", "packages": { system(): {
            "files": [{ "from": "server", "to": "{RES}/bin/server" }, { "from": "page", "to": "{RES}/app.asar/index.html" }],
            "settings": { "auto": false, "demo": true } } } }).to_string()).unwrap();
        assert!(add(&src).unwrap_err().contains(STEPS), "a modification without its steps is refused");
        fs::write(src.join(STEPS), "step ".repeat(60)).unwrap();
        add(&src).unwrap();

        // Pushed as profile files, then found by a computer that has nothing in its own store.
        let profile = root.join("repo/other-pc");
        for (rel, b) in export(&BTreeMap::new()) {
            fs::create_dir_all(profile.join(&rel).parent().unwrap()).unwrap();
            fs::write(profile.join(&rel), b).unwrap();
        }
        fs::remove_dir_all(store()).unwrap();
        let find = || rows(&root.join("repo")).remove(0);
        assert_eq!((find().state, find().can_remove), (State::Ready, false));
        assert!(pending(&profile, &BTreeMap::new()) && !pending(&profile, &BTreeMap::from([("demo".into(), false)])));

        assert_eq!(apply(&profile, &BTreeMap::new()), ["Demo · installed"]);
        let settings = || serde_json::from_slice::<Value>(&fs::read(root.join("config/settings.json")).unwrap()).unwrap();
        let at = || Wave::find().unwrap();
        assert_eq!(at().current("{RES}/bin/server").unwrap(), b"changed");
        assert_eq!(at().current("{RES}/app.asar/index.html").unwrap(), b"new page");
        assert_eq!(settings(), json!({ "term:fontsize": 13, "auto": false, "demo": true }));
        assert_eq!((find().state, find().can_remove), (State::Installed, true));
        if cfg!(target_os = "macos") {
            tool("codesign", &["--verify", "--strict", &w.to_string_lossy()]).unwrap();
        }

        // Another modification of the same file must not silently undo this one.
        let mut clash = find().m;
        (clash.id, clash.name) = ("clash".into(), "Clash".into());
        let pkg = clash.packages.get_mut(&system()).unwrap();
        pkg.files.truncate(1);
        pkg.files[0].sha256 = sha(b"third");
        let cdir = root.join("clash");
        fs::create_dir_all(cdir.join("packages").join(system())).unwrap();
        fs::write(cdir.join("packages").join(system()).join("server"), b"third").unwrap();
        assert!(put_in(&cdir, &clash).unwrap_err().contains("Demo"));

        // A second one that needs the same setting, taken out in the order that could lose it.
        let two = root.join("work2");
        fs::create_dir_all(two.join("packages/any")).unwrap();
        fs::write(two.join("packages/any/extra"), b"extra").unwrap();
        fs::write(two.join(STEPS), "step ".repeat(60)).unwrap();
        fs::write(two.join(META), json!({ "id": "two", "name": "Two", "packages": { "any": {
            "files": [{ "from": "extra", "to": "{RES}/bin/extra" }], "settings": { "auto": false } } } }).to_string()).unwrap();
        add(&two).unwrap();
        install(&store().join("two")).unwrap();
        remove(&find().m).unwrap();
        assert_eq!(settings(), json!({ "term:fontsize": 13, "auto": false }), "the second one still needs it");
        remove(&read(&store().join("two")).unwrap()).unwrap();
        fs::remove_dir_all(store().join("two")).unwrap();
        assert_eq!(at().current("{RES}/bin/server").unwrap(), b"official");
        assert_eq!(at().current("{RES}/app.asar/index.html").unwrap(), b"old page");
        assert_eq!(settings(), json!({ "term:fontsize": 13, "auto": true }));

        // Damaged on the way, or for another system: Wave stays as it is.
        fs::write(store().join("demo/packages").join(system()).join("server"), b"cut").unwrap();
        assert!(install(&store().join("demo")).unwrap_err().contains("damaged"));
        let mut m = read(&store().join("demo")).unwrap();
        m.packages = BTreeMap::from([("plan9-mips".to_string(), m.packages.remove(&system()).unwrap())]);
        fs::write(store().join("demo").join(META), serde_json::to_vec(&m).unwrap()).unwrap();
        assert!(install(&store().join("demo")).unwrap_err().contains(STEPS));
        assert_eq!(at().current("{RES}/bin/server").unwrap(), b"official");
        let _ = fs::remove_dir_all(&root);
    }
}
