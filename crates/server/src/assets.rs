//! Client-only resource archive and the optional TCP download service.
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Cursor, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;
use vice_resources::core::valid_resource_name;
use vice_resources::{manifest, Manifest, ScriptSet};

pub const MAX_PACK: usize = 64 * 1024 * 1024;

struct ClientResource {
    manifest: Manifest,
    root: PathBuf,
}
fn select(
    resources: &Path,
    name: &str,
    selected: &mut BTreeMap<String, ClientResource>,
) -> Result<(), String> {
    if selected.contains_key(name) {
        return Ok(());
    }
    if !valid_resource_name(name) {
        return Err(format!("invalid resource '{name}'"));
    }
    let root = resources
        .join(name)
        .canonicalize()
        .map_err(|e| e.to_string())?;
    if !root.starts_with(resources) {
        return Err(format!("resource '{name}' escapes the resources directory"));
    }
    let manifest = manifest::load(&root)?;
    let dependencies = manifest.dependencies.clone();
    selected.insert(name.to_string(), ClientResource { manifest, root });
    for dep in dependencies {
        select(resources, &dep, selected)?;
    }
    Ok(())
}
fn relative(root: &Path, file: &Path) -> Result<String, String> {
    let canonical = file.canonicalize().map_err(|e| e.to_string())?;
    if !canonical.starts_with(root) {
        return Err(format!("asset '{}' escapes its resource", file.display()));
    }
    let relative = file
        .strip_prefix(root)
        .map_err(|e| e.to_string())?
        .to_string_lossy()
        .replace('\\', "/");
    if relative.contains(['\n', '\r', '\0', '\"']) || !relative.is_ascii() {
        return Err(format!("unsupported archive path '{relative}'"));
    }
    Ok(relative)
}
fn literal(value: &str) -> Result<String, String> {
    if !value.is_ascii() || value.contains(['\n', '\r', '\0', '\"', '\\']) {
        return Err("invalid client manifest metadata".into());
    }
    Ok(format!("\"{value}\""))
}
fn manifest_line(out: &mut String, key: &str, values: &[String]) -> Result<(), String> {
    if values.is_empty() {
        return Ok(());
    }
    let values = values
        .iter()
        .map(|v| literal(v))
        .collect::<Result<Vec<_>, _>>()?;
    out.push_str(&format!("{key} {{ {} }}\n", values.join(", ")));
    Ok(())
}

pub fn build_client_pack(directory: &Path, startup: Option<&[String]>) -> Result<Vec<u8>, String> {
    let resources = directory.canonicalize().map_err(|e| e.to_string())?;
    let mut selected = BTreeMap::new();
    if let Some(names) = startup {
        for name in names {
            select(&resources, name, &mut selected)?;
        }
    } else {
        for entry in std::fs::read_dir(&resources)
            .map_err(|e| e.to_string())?
            .flatten()
        {
            if manifest::manifest_path(&entry.path()).is_some() {
                if let Some(name) = entry.file_name().to_str() {
                    select(&resources, name, &mut selected)?;
                }
            }
        }
    }
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    let mut bytes = 0usize;
    let mut count = 0usize;
    for (name, resource) in selected {
        let m = resource.manifest;
        let mut output = format!("fx_version {}\n", literal(&m.fx_version)?);
        manifest_line(&mut output, "games", &m.games)?;
        manifest_line(&mut output, "dependencies", &m.dependencies)?;
        if m.lua54 {
            output.push_str("lua54 'yes'\n");
        }
        let mut public = BTreeSet::new();
        for (key, files) in [
            (
                "shared_scripts",
                m.resolve_scripts(&resource.root, ScriptSet::Shared)?,
            ),
            (
                "client_scripts",
                m.resolve_scripts(&resource.root, ScriptSet::Client)?,
            ),
            ("files", m.resolve_files(&resource.root)?),
        ] {
            let mut names = Vec::new();
            for file in files {
                let rel = relative(&resource.root, &file)?;
                if rel == "fxmanifest.lua" || rel == "__resource.lua" {
                    return Err("resource manifest cannot be a downloadable asset".into());
                }
                names.push(rel.clone());
                public.insert((rel, file));
            }
            manifest_line(&mut output, key, &names)?;
        }
        if let Some(page) = m.ui_page {
            let file = manifest::safe_join(&resource.root, &page)?;
            let rel = relative(&resource.root, &file)?;
            output.push_str(&format!("ui_page {}\n", literal(&rel)?));
            public.insert((rel, file));
        }
        zip.start_file(format!("{name}/fxmanifest.lua"), options)
            .map_err(|e| e.to_string())?;
        zip.write_all(output.as_bytes())
            .map_err(|e| e.to_string())?;
        bytes += output.len();
        count += 1;
        for (rel, file) in public {
            let mut input = std::fs::File::open(file).map_err(|e| e.to_string())?;
            let remaining = MAX_PACK
                .checked_sub(bytes)
                .ok_or("client resource pack too large")?;
            let mut data = Vec::new();
            Read::by_ref(&mut input)
                .take(remaining as u64 + 1)
                .read_to_end(&mut data)
                .map_err(|e| e.to_string())?;
            bytes += data.len();
            count += 1;
            if bytes > MAX_PACK || count > 4096 {
                return Err("client resource pack exceeds limits".into());
            }
            zip.start_file(format!("{name}/{rel}"), options)
                .map_err(|e| e.to_string())?;
            zip.write_all(&data).map_err(|e| e.to_string())?;
        }
    }
    let bytes = zip.finish().map_err(|e| e.to_string())?.into_inner();
    if bytes.len() > MAX_PACK {
        return Err("compressed resource pack too large".into());
    }
    Ok(bytes)
}

pub struct ClientAssetHost {
    stop: Arc<AtomicBool>,
}
impl ClientAssetHost {
    pub fn bind(address: SocketAddr, archive: Vec<u8>) -> std::io::Result<Self> {
        let listener = TcpListener::bind(address)?;
        listener.set_nonblocking(true)?;
        let hash = format!("{:x}", Sha256::digest(&archive));
        let metadata = serde_json::to_vec(
            &serde_json::json!({"version":1,"size":archive.len(),"sha256":hash}),
        )
        .map_err(std::io::Error::other)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let archive = Arc::new(archive);
        let metadata = Arc::new(metadata);
        std::thread::Builder::new()
            .name("6ixm-assets".into())
            .spawn(move || {
                while !stopped.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => serve(stream, &archive, &metadata),
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10))
                        }
                        Err(_) => break,
                    }
                }
            })?;
        Ok(Self { stop })
    }
}
impl Drop for ClientAssetHost {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}
fn serve(mut stream: TcpStream, archive: &[u8], metadata: &[u8]) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let mut header = Vec::new();
    let mut buffer = [0u8; 1024];
    while header.len() < 8192 {
        let Ok(n) = stream.read(&mut buffer) else {
            return;
        };
        if n == 0 {
            return;
        }
        header.extend_from_slice(&buffer[..n]);
        if header.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let line = String::from_utf8_lossy(&header);
    let mut parts = line.lines().next().unwrap_or("").split_whitespace();
    let (status, mime, body) = match (parts.next(), parts.next()) {
        (Some("GET"), Some("/resources/manifest.json")) => ("200 OK", "application/json", metadata),
        (Some("GET"), Some("/resources/client.zip")) => ("200 OK", "application/zip", archive),
        _ => ("404 Not Found", "text/plain", b"Not found".as_slice()),
    };
    let head = format!("HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",body.len());
    let _ = stream
        .write_all(head.as_bytes())
        .and_then(|_| stream.write_all(body));
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn client_archive_omits_private_server_scripts() {
        let root = std::env::temp_dir().join(format!("6ixm-pack-test-{}", std::process::id()));
        let resource = root.join("test");
        std::fs::create_dir_all(&resource).unwrap();
        std::fs::write(resource.join("fxmanifest.lua"), "fx_version 'cerulean'\nserver_script 'secret.lua'\nclient_script 'client.js'\nui_page 'index.html'\nfiles {'index.html'}").unwrap();
        std::fs::write(resource.join("secret.lua"), "private = true").unwrap();
        std::fs::write(resource.join("client.js"), "console.log('client')").unwrap();
        std::fs::write(resource.join("index.html"), "<h1>Test</h1>").unwrap();
        let archive = build_client_pack(&root, Some(&["test".into()])).unwrap();
        let mut zip = zip::ZipArchive::new(Cursor::new(archive)).unwrap();
        assert!(zip.by_name("test/secret.lua").is_err());
        let mut manifest = String::new();
        zip.by_name("test/fxmanifest.lua")
            .unwrap()
            .read_to_string(&mut manifest)
            .unwrap();
        assert!(!manifest.contains("secret.lua"));
        assert!(zip.by_name("test/client.js").is_ok());
        assert!(zip.by_name("test/index.html").is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }
}
