//! Resolve one upstream revision. Neither the API nor the administrator can
//! supply a download URL. All files are matched against the same Git tree.
use super::*;
use crate::app_server_proxy::ProxyConfig;
use ring::digest;
use sha2::{Digest, Sha256};

const TREE: &str = "https://api.github.com/repos/xqy2006/ModelTrace/git/trees/main?recursive=1";
const BLOBS: &str = "https://api.github.com/repos/xqy2006/ModelTrace/git/blobs";
const RAW: &str = "https://raw.githubusercontent.com/xqy2006/ModelTrace";
const LICENSE: &str = include_str!("../../modeltrace/LICENSE");
const FILES: [(&str, usize); 3] = [
    ("static/fingerprint-core.js", 1024 * 1024),
    ("static/challenge-browser.js", 64 * 1024),
    ("data/gpt_bank.json", 16 * 1024 * 1024),
];
pub(crate) const MAX_CACHE: usize = 39 * 1024 * 1024;

impl Sources {
    fn files(&self) -> [&str; 3] {
        [&self.core, &self.challenges, &self.bank]
    }
}
pub(super) fn valid_sizes(sources: &Sources) -> bool {
    sources
        .files()
        .into_iter()
        .zip(FILES)
        .all(|(file, (_, max))| (1..=max).contains(&file.len()))
}
fn invalid() -> Error {
    Error::new(
        "MODEL_TRACE_INTEGRITY",
        "上游文件不完整、许可变化或版本校验失败。",
    )
}
fn network() -> Error {
    Error::new(
        "MODEL_TRACE_DOWNLOAD",
        "无法获取 ModelTrace，请检查 GitHub 访问、系统代理和请求限额。",
    )
}

// Git blob identity for matching files in the HTTPS tree, not a signature.
fn blob_id(file: &str) -> String {
    let mut hash = digest::Context::new(&digest::SHA1_FOR_LEGACY_USE_ONLY);
    hash.update(format!("blob {}\0", file.len()).as_bytes());
    hash.update(file.as_bytes());
    hex::encode(hash.finish())
}
#[derive(Deserialize)]
struct Tree {
    sha: String,
    truncated: bool,
    tree: Vec<Entry>,
}
#[derive(Deserialize)]
struct Entry {
    path: String,
    sha: String,
    size: Option<usize>,
    #[serde(rename = "type")]
    kind: String,
}
impl Entry {
    fn matches(&self, file: &str) -> bool {
        self.size == Some(file.len()) && self.sha == blob_id(file)
    }
}
impl Tree {
    fn entry(&self, path: &str, limit: usize) -> Result<&Entry> {
        let mut entries = self.tree.iter().filter(|item| item.path == path);
        let entry = entries.next().ok_or_else(invalid)?;
        if entries.next().is_some()
            || entry.kind != "blob"
            || !valid_id(&entry.sha)
            || !entry.size.is_some_and(|s| (1..=limit).contains(&s))
        {
            return Err(invalid());
        }
        Ok(entry)
    }
    fn changes(&self, current: &Sources) -> Result<[bool; 3]> {
        if self.truncated || !valid_id(&self.sha) || !self.entry("LICENSE", 8192)?.matches(LICENSE)
        {
            return Err(invalid());
        }
        let mut changed = [false; 3];
        for (index, (path, limit)) in FILES.into_iter().enumerate() {
            changed[index] = !self.entry(path, limit)?.matches(current.files()[index]);
        }
        if self.sha == current.revision && changed.contains(&true) {
            return Err(invalid());
        }
        Ok(changed)
    }
}

async fn read(client: &reqwest::Client, url: &str, max: usize) -> Result<Vec<u8>> {
    let mut request = client.get(url);
    if url.starts_with(BLOBS) {
        request = request.header(reqwest::header::ACCEPT, "application/vnd.github.raw+json");
    }
    let mut response = request.send().await.map_err(|_| network())?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(network());
    }
    if response.content_length().is_some_and(|s| s > max as u64) {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| network())? {
        if chunk.len() > max - bytes.len() {
            return Err(invalid());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

pub(crate) enum Outcome {
    Current,
    Available(String),
    Install(Prepared),
}
pub(crate) struct Prepared {
    pub bundle: Arc<Bundle>,
    pub bytes: Vec<u8>,
    pub digest: String,
}
impl Prepared {
    pub(crate) fn encode(bundle: Arc<Bundle>) -> Result<Self> {
        let bytes = serde_json::to_vec(&bundle.sources)?;
        if bytes.len() > MAX_CACHE {
            return Err(invalid());
        }
        let digest = hex::encode(Sha256::digest(&bytes));
        Ok(Self {
            bundle,
            bytes,
            digest,
        })
    }
}
pub(crate) fn cached(bytes: &[u8], digest: &str) -> Result<Arc<Bundle>> {
    if bytes.len() > MAX_CACHE || digest != hex::encode(Sha256::digest(bytes)) {
        return Err(invalid());
    }
    Bundle::parse(serde_json::from_slice(bytes)?)
}

pub(crate) async fn fetch(current: &Bundle, install: bool) -> Result<Outcome> {
    let client = ProxyConfig::default()
        .resolved()
        .await
        .and_then(|p| p.client_builder())
        .map_err(|_| network())?
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("codex-relay/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(90))
        .build()
        .map_err(|_| network())?;
    let bytes = read(&client, TREE, 4 * 1024 * 1024).await?;
    let tree: Tree = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    let result = resolve(tree, current, install, |url, limit| {
        let client = client.clone();
        async move { read(&client, &url, limit).await }
    })
    .await?;
    if let Outcome::Install(candidate) = &result {
        candidate.bundle.verify().await?;
    }
    Ok(result)
}

async fn resolve<F: Future<Output = Result<Vec<u8>>> + Send>(
    tree: Tree,
    current: &Bundle,
    install: bool,
    download: impl Fn(String, usize) -> F,
) -> Result<Outcome> {
    let changed = tree.changes(&current.sources)?;
    if !changed.contains(&true) {
        return Ok(Outcome::Current);
    }
    if !install {
        return Ok(Outcome::Available(tree.sha));
    }
    let mut files = [String::new(), String::new(), String::new()];
    for (index, (path, limit)) in FILES.into_iter().enumerate() {
        let entry = tree.entry(path, limit)?;
        if !changed[index] {
            files[index] = current.sources.files()[index].to_owned();
            continue;
        }
        // The object API works even when the raw file host is unavailable. Both
        // paths use the same pinned object ID and byte limit, never a moving ref.
        let mut failure = invalid();
        for url in [
            format!("{BLOBS}/{}", entry.sha),
            format!("{RAW}/{}/{path}", tree.sha),
        ] {
            match download(url, limit).await {
                Ok(bytes) => {
                    let file = String::from_utf8(bytes).map_err(|_| invalid())?;
                    if entry.matches(&file) {
                        files[index] = file;
                        break;
                    }
                    failure = invalid();
                }
                Err(error) => failure = error,
            }
        }
        if files[index].is_empty() {
            return Err(failure);
        }
    }
    let [core, challenges, bank] = files;
    let candidate = tokio::task::spawn_blocking(move || {
        Prepared::encode(Bundle::parse(Sources {
            revision: tree.sha,
            core,
            challenges,
            bank,
        })?)
    })
    .await
    .map_err(|_| invalid())??;
    Ok(Outcome::Install(candidate))
}

#[cfg(test)]
pub(crate) fn fixture() -> Prepared {
    let mut sources: Sources =
        serde_json::from_slice(&serde_json::to_vec(&BUILTIN.sources).unwrap()).unwrap();
    sources.revision = "b".repeat(40);
    sources.challenges.push('\n');
    Prepared::encode(Bundle::parse(sources).unwrap()).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn tree() -> Tree {
        let entry = |path: &str, file: &str| Entry {
            path: path.into(),
            sha: blob_id(file),
            size: Some(file.len()),
            kind: "blob".into(),
        };
        let mut tree = vec![entry("LICENSE", LICENSE)];
        for ((path, _), file) in FILES.into_iter().zip(BUILTIN.sources.files()) {
            tree.push(entry(path, file));
        }
        Tree {
            sha: "b".repeat(40),
            truncated: false,
            tree,
        }
    }
    #[tokio::test]
    async fn only_changed_files_download_from_a_single_pinned_commit() {
        let no_download = |_: String, _| async { panic!("unexpected download") };
        assert!(matches!(
            resolve(tree(), &BUILTIN, true, no_download).await.unwrap(),
            Outcome::Current
        ));
        let candidate = fixture();
        let file = &candidate.bundle.sources.challenges;
        let changed = || {
            let mut tree = tree();
            tree.tree[2].sha = blob_id(file);
            tree.tree[2].size = Some(file.len());
            tree
        };
        assert!(
            matches!(resolve(changed(),&BUILTIN,false,no_download).await.unwrap(),Outcome::Available(id) if id == "b".repeat(40))
        );
        let result = resolve(changed(), &BUILTIN, true, |url: String, limit| async move {
            if url == format!("{BLOBS}/{}", blob_id(file)) {
                return Err(network());
            }
            assert_eq!(
                url,
                format!("{RAW}/{}/static/challenge-browser.js", "b".repeat(40))
            );
            assert_eq!(limit, 64 * 1024);
            Ok(file.as_bytes().to_vec())
        })
        .await
        .unwrap();
        let Outcome::Install(prepared) = result else {
            panic!()
        };
        assert_eq!(prepared.digest, candidate.digest);
        assert!(
            resolve(changed(), &BUILTIN, true, |_: String, _| async move {
                Ok(vec![0; file.len()])
            })
            .await
            .is_err()
        );
    }
    #[test]
    fn incomplete_tree_changed_license_bad_size_and_incompatible_bank_are_rejected() {
        let mut changed = tree();
        changed.truncated = true;
        assert!(changed.changes(&BUILTIN.sources).is_err());
        changed = tree();
        changed.tree[0].sha = "f".repeat(40);
        assert!(changed.changes(&BUILTIN.sources).is_err());
        changed = tree();
        changed.tree[3].size = Some(FILES[2].1 + 1);
        assert!(changed.changes(&BUILTIN.sources).is_err());
        changed.tree.pop();
        assert!(changed.changes(&BUILTIN.sources).is_err());
        changed = tree();
        changed.sha = "../../main".into();
        assert!(changed.changes(&BUILTIN.sources).is_err());
        let prepared = fixture();
        let mut sources: Sources = serde_json::from_slice(&prepared.bytes).unwrap();
        sources.bank = sources.bank.replace("absolute-dominance-v6-bank", "v7");
        assert!(Bundle::parse(sources).is_err());
        assert!(cached(&prepared.bytes[1..], &prepared.digest).is_err());
    }
    #[tokio::test]
    #[ignore = "reads the public upstream Git tree over HTTPS"]
    async fn live_model_trace_check() {
        match fetch(&BUILTIN, false).await.unwrap() {
            Outcome::Current => println!("bundled files match upstream {}", BUILTIN.revision()),
            Outcome::Available(id) => println!("new bundle available at {id}"),
            Outcome::Install(_) => panic!("check must not install"),
        }
    }
}
