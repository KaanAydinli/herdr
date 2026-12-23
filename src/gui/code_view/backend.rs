//! Filesystem backend for the native GUI Code view.
//!
//! Local endpoints read and write directly on disk. Remote SSH endpoints keep
//! one persistent compressed SSH worker per target (`python3 -u -c ...`), so
//! directory listing, file reads/writes, and searches run over a single warm
//! channel with ~5ms latency and zero per-frame round-trips. Binary documents
//! (PDF, DOCX, images) are cached once in a local temp directory keyed by
//! `(target, remote_path, size, mtime_ms)` so page rendering, zooming, and
//! panning run 100% locally on the GPU.

use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const MAX_READ_BYTES: usize = 64 * 1024 * 1024;
const MAX_SEARCH_HITS: usize = 250;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum BackendTarget {
    Local,
    Ssh(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct DirEntry {
    pub(crate) name: String,
    pub(crate) path: String,
    pub(crate) is_dir: bool,
    pub(crate) size: u64,
    pub(crate) mtime_ms: i64,
}

#[derive(Clone, Debug)]
pub(crate) struct FileData {
    pub(crate) bytes: Vec<u8>,
    pub(crate) mtime_ms: i64,
    /// Local path on disk (for Local endpoints this is the original file; for
    /// SSH endpoints this is the locally cached mirror file for PDF/DOCX/image
    /// tools like `pdftoppm`, `pdfinfo`, `soffice`, and `docx`).
    pub(crate) local_mirror: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SearchHit {
    pub(crate) path: String,
    pub(crate) rel_path: String,
    pub(crate) row: usize,
    pub(crate) preview: String,
}

/// Persistent remote Python worker reading one JSON request per line and
/// writing one JSON response per line.
const SSH_WORKER_PY: &str = r#"
import base64, json, os, shutil, subprocess, sys, tempfile

MAX_BYTES = 64 * 1024 * 1024
SKIP_DIRS = {'.git', 'target', 'node_modules', '__pycache__', '.venv', 'venv', '.mypy_cache', '.pytest_cache'}

def mtime_ms(st):
    return int(st.st_mtime * 1000)

def handle(req):
    op = req.get('op')
    if op == 'list_dir':
        path = os.path.realpath(os.path.expanduser(req['path']))
        entries = []
        with os.scandir(path) as it:
            for e in it:
                try:
                    st = e.stat(follow_symlinks=True)
                    is_dir = e.is_dir(follow_symlinks=True)
                    entries.append({
                        'name': e.name,
                        'path': os.path.join(path, e.name),
                        'is_dir': is_dir,
                        'size': 0 if is_dir else st.st_size,
                        'mtime_ms': mtime_ms(st),
                    })
                except OSError:
                    pass
        entries.sort(key=lambda x: (not x['is_dir'], x['name'].lower()))
        return {'ok': True, 'root': path, 'entries': entries}
    elif op == 'stat':
        path = os.path.expanduser(req['path'])
        st = os.stat(path)
        return {'ok': True, 'size': st.st_size, 'mtime_ms': mtime_ms(st)}
    elif op == 'read_file':
        path = os.path.expanduser(req['path'])
        st = os.stat(path)
        if st.st_size > MAX_BYTES:
            return {'ok': False, 'error': f'File exceeds {MAX_BYTES // (1024*1024)} MiB limit'}
        with open(path, 'rb') as f:
            data = f.read(MAX_BYTES + 1)
        if len(data) > MAX_BYTES:
            return {'ok': False, 'error': 'File exceeds size limit'}
        return {
            'ok': True,
            'size': len(data),
            'mtime_ms': mtime_ms(st),
            'data_b64': base64.b64encode(data).decode('ascii'),
        }
    elif op == 'write_file':
        path = os.path.expanduser(req['path'])
        data = base64.b64decode(req['data_b64'])
        parent = os.path.dirname(path) or '.'
        fd, tmp = tempfile.mkstemp(prefix='.herdr-code-', dir=parent)
        try:
            with os.fdopen(fd, 'wb') as f:
                f.write(data)
            if os.path.exists(path):
                try:
                    os.chmod(tmp, os.stat(path).st_mode & 0o777)
                except OSError:
                    pass
            os.replace(tmp, path)
        except Exception:
            try:
                os.unlink(tmp)
            except OSError:
                pass
            raise
        st = os.stat(path)
        return {'ok': True, 'size': st.st_size, 'mtime_ms': mtime_ms(st)}
    elif op == 'create_file':
        path = os.path.expanduser(req['path'])
        parent = os.path.dirname(path)
        if parent:
            os.makedirs(parent, exist_ok=True)
        with open(path, 'xb'):
            pass
        return {'ok': True}
    elif op == 'create_dir':
        path = os.path.expanduser(req['path'])
        os.makedirs(path, exist_ok=False)
        return {'ok': True}
    elif op == 'rename':
        old = os.path.expanduser(req['old_path'])
        new = os.path.expanduser(req['new_path'])
        if os.path.exists(new):
            return {'ok': False, 'error': 'Target already exists'}
        os.rename(old, new)
        return {'ok': True}
    elif op == 'delete':
        path = os.path.expanduser(req['path'])
        if os.path.isdir(path) and not os.path.islink(path):
            shutil.rmtree(path)
        else:
            os.unlink(path)
        return {'ok': True}
    elif op == 'search_files':
        root = os.path.realpath(os.path.expanduser(req['root']))
        q = req.get('query', '').lower()
        limit = int(req.get('limit', 200))
        hits = []
        rg = shutil.which('rg')
        if rg:
            p = subprocess.run([rg, '--files', '--hidden', '--glob', '!.git'], cwd=root, capture_output=True, text=True, timeout=10)
            lines = p.stdout.splitlines()
        else:
            lines = []
            for dp, dns, fns in os.walk(root):
                dns[:] = [d for d in dns if d not in SKIP_DIRS]
                for fn in fns:
                    lines.append(os.path.relpath(os.path.join(dp, fn), root))
        for rel in lines:
            if not q or q in rel.lower():
                hits.append({'path': os.path.join(root, rel), 'rel_path': rel, 'row': 0, 'preview': ''})
                if len(hits) >= limit:
                    break
        return {'ok': True, 'hits': hits}
    elif op == 'search_text':
        root = os.path.realpath(os.path.expanduser(req['root']))
        q = req.get('query', '')
        limit = int(req.get('limit', 200))
        if not q:
            return {'ok': True, 'hits': []}
        hits = []
        rg = shutil.which('rg')
        if rg:
            p = subprocess.run(
                [rg, '-n', '--no-heading', '--color=never', '-F', '-i', '--max-count', '5', '--glob', '!.git', q, '.'],
                cwd=root, capture_output=True, text=True, timeout=15
            )
            for line in p.stdout.splitlines():
                parts = line.split(':', 2)
                if len(parts) == 3:
                    rel = parts[0].lstrip('./')
                    try:
                        row = max(0, int(parts[1]) - 1)
                    except ValueError:
                        row = 0
                    hits.append({'path': os.path.join(root, rel), 'rel_path': rel, 'row': row, 'preview': parts[2].strip()[:160]})
                    if len(hits) >= limit:
                        break
        else:
            ql = q.lower()
            for dp, dns, fns in os.walk(root):
                dns[:] = [d for d in dns if d not in SKIP_DIRS]
                for fn in fns:
                    full = os.path.join(dp, fn)
                    rel = os.path.relpath(full, root)
                    try:
                        if os.path.getsize(full) > 2 * 1024 * 1024:
                            continue
                        with open(full, 'r', errors='ignore') as f:
                            for idx, line in enumerate(f):
                                if ql in line.lower():
                                    hits.append({'path': full, 'rel_path': rel, 'row': idx, 'preview': line.strip()[:160]})
                                    if len(hits) >= limit:
                                        break
                    except OSError:
                        pass
                    if len(hits) >= limit:
                        break
                if len(hits) >= limit:
                    break
        return {'ok': True, 'hits': hits}
    return {'ok': False, 'error': f'unknown op: {op}'}

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    try:
        req = json.loads(raw)
        resp = handle(req)
    except Exception as e:
        resp = {'ok': False, 'error': str(e)}
    sys.stdout.write(json.dumps(resp) + '\n')
    sys.stdout.flush()
"#;

struct SshWorker {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Drop for SshWorker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl SshWorker {
    fn spawn(target: &str) -> io::Result<Self> {
        let script_b64 = base64::engine::general_purpose::STANDARD.encode(SSH_WORKER_PY);
        let remote_cmd =
            format!("python3 -u -c 'import base64;exec(base64.b64decode(\"{script_b64}\"))'");
        let mut child = Command::new("ssh")
            .args([
                "-C",
                "-T",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=3",
                target,
                &remote_cmd,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("ssh worker missing stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("ssh worker missing stdout"))?;
        Ok(Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
        })
    }

    fn call(&mut self, request: &serde_json::Value) -> io::Result<serde_json::Value> {
        let line = serde_json::to_string(request).map_err(io::Error::other)?;
        self.stdin.write_all(line.as_bytes())?;
        self.stdin.write_all(b"\n")?;
        self.stdin.flush()?;
        let mut response = String::new();
        let read = self.stdout.read_line(&mut response)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "SSH worker disconnected",
            ));
        }
        serde_json::from_str(&response).map_err(io::Error::other)
    }
}

struct WorkerPool {
    workers: HashMap<String, Arc<Mutex<Option<SshWorker>>>>,
}

fn worker_pool() -> &'static Mutex<WorkerPool> {
    static POOL: OnceLock<Mutex<WorkerPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        Mutex::new(WorkerPool {
            workers: HashMap::new(),
        })
    })
}

fn ssh_call(target: &str, request: serde_json::Value) -> io::Result<serde_json::Value> {
    let slot = {
        let mut pool = worker_pool()
            .lock()
            .map_err(|_| io::Error::other("SSH worker pool poisoned"))?;
        pool.workers
            .entry(target.to_owned())
            .or_insert_with(|| Arc::new(Mutex::new(None)))
            .clone()
    };
    let mut guard = slot
        .lock()
        .map_err(|_| io::Error::other("SSH worker slot poisoned"))?;
    for attempt in 0..2 {
        if guard.is_none() {
            *guard = Some(SshWorker::spawn(target)?);
        }
        let result = guard.as_mut().expect("worker present").call(&request);
        match result {
            Ok(resp) => {
                if resp.get("ok").and_then(|v| v.as_bool()) == Some(true) {
                    return Ok(resp);
                }
                let err = resp
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Remote operation failed");
                return Err(io::Error::other(err.to_owned()));
            }
            Err(_) if attempt == 0 => {
                // Reconnect once if the SSH connection dropped.
                *guard = None;
            }
            Err(err) => {
                *guard = None;
                return Err(err);
            }
        }
    }
    Err(io::Error::other("SSH request failed"))
}

fn mirror_root() -> io::Result<&'static Path> {
    static DIR: OnceLock<io::Result<tempfile::TempDir>> = OnceLock::new();
    match DIR.get_or_init(|| {
        tempfile::Builder::new()
            .prefix("herdr-code-cache-")
            .tempdir()
    }) {
        Ok(dir) => Ok(dir.path()),
        Err(err) => Err(io::Error::new(err.kind(), err.to_string())),
    }
}

fn remote_mirror_path(
    target: &str,
    remote_path: &str,
    mtime_ms: i64,
    size: u64,
) -> io::Result<PathBuf> {
    let root = mirror_root()?;
    let mut hasher = Sha256::new();
    hasher.update(target.as_bytes());
    hasher.update(b"\0");
    hasher.update(remote_path.as_bytes());
    hasher.update(mtime_ms.to_le_bytes());
    hasher.update(size.to_le_bytes());
    let hex = format!("{:x}", hasher.finalize());
    let ext = Path::new(remote_path)
        .extension()
        .and_then(|s| s.to_str())
        .filter(|s| s.len() <= 12 && s.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or("bin");
    Ok(root.join(format!("{}.{ext}", &hex[..24])))
}

fn local_mtime_ms(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub(crate) fn list_dir(target: &BackendTarget, path: &str) -> io::Result<(String, Vec<DirEntry>)> {
    match target {
        BackendTarget::Local => {
            let expanded = expand_local_tilde(path);
            let canonical = fs::canonicalize(&expanded).unwrap_or(expanded);
            let mut entries = Vec::new();
            for entry in fs::read_dir(&canonical)? {
                let Ok(entry) = entry else {
                    continue;
                };
                let entry_path = entry.path();
                let Ok(meta) = fs::metadata(&entry_path) else {
                    continue;
                };
                let is_dir = meta.is_dir();
                entries.push(DirEntry {
                    name: entry.file_name().to_string_lossy().into_owned(),
                    path: entry_path.to_string_lossy().into_owned(),
                    is_dir,
                    size: if is_dir { 0 } else { meta.len() },
                    mtime_ms: local_mtime_ms(&meta),
                });
            }
            entries.sort_by(|a, b| {
                b.is_dir
                    .cmp(&a.is_dir)
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            });
            Ok((canonical.to_string_lossy().into_owned(), entries))
        }
        BackendTarget::Ssh(host) => {
            let resp = ssh_call(host, serde_json::json!({ "op": "list_dir", "path": path }))?;
            let root = resp
                .get("root")
                .and_then(|v| v.as_str())
                .unwrap_or(path)
                .to_owned();
            let entries: Vec<DirEntry> = serde_json::from_value(
                resp.get("entries")
                    .cloned()
                    .unwrap_or(serde_json::Value::Array(Vec::new())),
            )
            .map_err(io::Error::other)?;
            Ok((root, entries))
        }
    }
}

pub(crate) fn read_file(target: &BackendTarget, path: &str) -> io::Result<FileData> {
    match target {
        BackendTarget::Local => {
            let local_path = expand_local_tilde(path);
            let meta = fs::metadata(&local_path)?;
            if !meta.is_file() {
                return Err(io::Error::other("Not a regular file"));
            }
            if meta.len() as usize > MAX_READ_BYTES {
                return Err(io::Error::other("File exceeds 64 MiB limit"));
            }
            let bytes = fs::read(&local_path)?;
            Ok(FileData {
                mtime_ms: local_mtime_ms(&meta),
                bytes,
                local_mirror: local_path,
            })
        }
        BackendTarget::Ssh(host) => {
            // Check remote stat first so we can reuse an existing local mirror cache hit.
            if let Ok(stat) = ssh_call(host, serde_json::json!({ "op": "stat", "path": path })) {
                if let (Some(size), Some(mtime_ms)) = (
                    stat.get("size").and_then(|v| v.as_u64()),
                    stat.get("mtime_ms").and_then(|v| v.as_i64()),
                ) {
                    if let Ok(mirror) = remote_mirror_path(host, path, mtime_ms, size) {
                        if let Ok(meta) = fs::metadata(&mirror) {
                            if meta.is_file() && meta.len() == size {
                                if let Ok(bytes) = fs::read(&mirror) {
                                    return Ok(FileData {
                                        bytes,
                                        mtime_ms,
                                        local_mirror: mirror,
                                    });
                                }
                            }
                        }
                    }
                }
            }
            let resp = ssh_call(host, serde_json::json!({ "op": "read_file", "path": path }))?;
            let b64 = resp
                .get("data_b64")
                .and_then(|v| v.as_str())
                .ok_or_else(|| io::Error::other("Missing remote file payload"))?;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(io::Error::other)?;
            let size = resp
                .get("size")
                .and_then(|v| v.as_u64())
                .unwrap_or(bytes.len() as u64);
            let mtime_ms = resp.get("mtime_ms").and_then(|v| v.as_i64()).unwrap_or(0);
            let mirror = remote_mirror_path(host, path, mtime_ms, size)?;
            let tmp = mirror.with_extension("part");
            fs::write(&tmp, &bytes)?;
            let _ = fs::rename(&tmp, &mirror);
            Ok(FileData {
                bytes,
                mtime_ms,
                local_mirror: mirror,
            })
        }
    }
}

pub(crate) fn write_file(target: &BackendTarget, path: &str, bytes: &[u8]) -> io::Result<i64> {
    match target {
        BackendTarget::Local => {
            let local_path = expand_local_tilde(path);
            let parent = local_path.parent().unwrap_or_else(|| Path::new("."));
            let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
            tmp.write_all(bytes)?;
            tmp.flush()?;
            if let Ok(meta) = fs::metadata(&local_path) {
                let _ = fs::set_permissions(tmp.path(), meta.permissions());
            }
            tmp.persist(&local_path).map_err(|e| e.error)?;
            let meta = fs::metadata(&local_path)?;
            Ok(local_mtime_ms(&meta))
        }
        BackendTarget::Ssh(host) => {
            let data_b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
            let resp = ssh_call(
                host,
                serde_json::json!({ "op": "write_file", "path": path, "data_b64": data_b64 }),
            )?;
            let mtime_ms = resp.get("mtime_ms").and_then(|v| v.as_i64()).unwrap_or(0);
            if let Ok(mirror) = remote_mirror_path(host, path, mtime_ms, bytes.len() as u64) {
                let _ = fs::write(&mirror, bytes);
            }
            Ok(mtime_ms)
        }
    }
}

pub(crate) fn create_file(target: &BackendTarget, path: &str) -> io::Result<()> {
    match target {
        BackendTarget::Local => {
            let p = expand_local_tilde(path);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(p)?;
            Ok(())
        }
        BackendTarget::Ssh(host) => {
            ssh_call(
                host,
                serde_json::json!({ "op": "create_file", "path": path }),
            )?;
            Ok(())
        }
    }
}

pub(crate) fn create_dir(target: &BackendTarget, path: &str) -> io::Result<()> {
    match target {
        BackendTarget::Local => {
            let p = expand_local_tilde(path);
            fs::create_dir(&p)
        }
        BackendTarget::Ssh(host) => {
            ssh_call(
                host,
                serde_json::json!({ "op": "create_dir", "path": path }),
            )?;
            Ok(())
        }
    }
}

pub(crate) fn rename_path(
    target: &BackendTarget,
    old_path: &str,
    new_path: &str,
) -> io::Result<()> {
    match target {
        BackendTarget::Local => {
            let old = expand_local_tilde(old_path);
            let new = expand_local_tilde(new_path);
            if new.exists() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "Target already exists",
                ));
            }
            fs::rename(old, new)
        }
        BackendTarget::Ssh(host) => {
            ssh_call(
                host,
                serde_json::json!({ "op": "rename", "old_path": old_path, "new_path": new_path }),
            )?;
            Ok(())
        }
    }
}

pub(crate) fn delete_path(target: &BackendTarget, path: &str) -> io::Result<()> {
    match target {
        BackendTarget::Local => {
            let p = expand_local_tilde(path);
            let meta = fs::symlink_metadata(&p)?;
            if meta.is_dir() {
                fs::remove_dir_all(p)
            } else {
                fs::remove_file(p)
            }
        }
        BackendTarget::Ssh(host) => {
            ssh_call(host, serde_json::json!({ "op": "delete", "path": path }))?;
            Ok(())
        }
    }
}

pub(crate) fn search_files(
    target: &BackendTarget,
    root: &str,
    query: &str,
) -> io::Result<Vec<SearchHit>> {
    match target {
        BackendTarget::Local => {
            let root_path = expand_local_tilde(root);
            let q = query.to_lowercase();
            let mut hits = Vec::new();
            let walker = ignore::WalkBuilder::new(&root_path)
                .hidden(false)
                .filter_entry(|entry| entry.file_name() != ".git")
                .build();
            for entry in walker.flatten() {
                if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                    continue;
                }
                let full = entry.path();
                let rel = full
                    .strip_prefix(&root_path)
                    .unwrap_or(full)
                    .to_string_lossy()
                    .into_owned();
                if q.is_empty() || rel.to_lowercase().contains(&q) {
                    hits.push(SearchHit {
                        path: full.to_string_lossy().into_owned(),
                        rel_path: rel,
                        row: 0,
                        preview: String::new(),
                    });
                    if hits.len() >= MAX_SEARCH_HITS {
                        break;
                    }
                }
            }
            Ok(hits)
        }
        BackendTarget::Ssh(host) => {
            let resp = ssh_call(
                host,
                serde_json::json!({
                    "op": "search_files",
                    "root": root,
                    "query": query,
                    "limit": MAX_SEARCH_HITS,
                }),
            )?;
            serde_json::from_value(
                resp.get("hits")
                    .cloned()
                    .unwrap_or(serde_json::Value::Array(Vec::new())),
            )
            .map_err(io::Error::other)
        }
    }
}

pub(crate) fn search_text(
    target: &BackendTarget,
    root: &str,
    query: &str,
) -> io::Result<Vec<SearchHit>> {
    if query.is_empty() {
        return Ok(Vec::new());
    }
    match target {
        BackendTarget::Local => {
            let root_path = expand_local_tilde(root);
            let q = query.to_lowercase();
            let mut hits = Vec::new();
            let walker = ignore::WalkBuilder::new(&root_path)
                .hidden(false)
                .filter_entry(|entry| entry.file_name() != ".git")
                .build();
            for entry in walker.flatten() {
                if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                    continue;
                }
                let full = entry.path();
                let Ok(meta) = fs::metadata(full) else {
                    continue;
                };
                if meta.len() > 2 * 1024 * 1024 {
                    continue;
                }
                let Ok(bytes) = fs::read(full) else {
                    continue;
                };
                if bytes.iter().take(4096).any(|&b| b == 0) {
                    continue;
                }
                let text = String::from_utf8_lossy(&bytes);
                let rel = full
                    .strip_prefix(&root_path)
                    .unwrap_or(full)
                    .to_string_lossy()
                    .into_owned();
                let mut per_file = 0;
                for (row, line) in text.lines().enumerate() {
                    if line.to_lowercase().contains(&q) {
                        hits.push(SearchHit {
                            path: full.to_string_lossy().into_owned(),
                            rel_path: rel.clone(),
                            row,
                            preview: line.trim().chars().take(160).collect(),
                        });
                        per_file += 1;
                        if hits.len() >= MAX_SEARCH_HITS || per_file >= 5 {
                            break;
                        }
                    }
                }
                if hits.len() >= MAX_SEARCH_HITS {
                    break;
                }
            }
            Ok(hits)
        }
        BackendTarget::Ssh(host) => {
            let resp = ssh_call(
                host,
                serde_json::json!({
                    "op": "search_text",
                    "root": root,
                    "query": query,
                    "limit": MAX_SEARCH_HITS,
                }),
            )?;
            serde_json::from_value(
                resp.get("hits")
                    .cloned()
                    .unwrap_or(serde_json::Value::Array(Vec::new())),
            )
            .map_err(io::Error::other)
        }
    }
}

pub(crate) fn parent_dir(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let idx = trimmed.rfind('/')?;
    if idx == 0 {
        Some("/".to_owned())
    } else {
        Some(trimmed[..idx].to_owned())
    }
}

pub(crate) fn join_path(dir: &str, name: &str) -> String {
    let dir = dir.trim_end_matches('/');
    if dir.is_empty() {
        format!("/{name}")
    } else {
        format!("{dir}/{name}")
    }
}

pub(crate) fn file_name(path: &str) -> &str {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(path)
}

fn expand_local_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
    } else if path == "~" {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home);
        }
    }
    PathBuf::from(path)
}
