//! 更新检查、附件下载与升级时的 PAC 版本迁移（对应 C# `Controller/Service/UpdateChecker.cs`）。
//! 末尾另含自动更新安装的纯逻辑：解包、暂存、替换、清理旧备份、等旧进程退出、启动新实例。
//!
//! 仓库坐标 [`RELEASE_FEED_URL`] 指向 GitHub Releases API；若留空则隐藏更新检查功能。

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

use crate::config::GuiConfig;
use crate::net::{FetchError, Fetcher, UPDATE_MAX_BYTES};
use crate::pac::{generate_pac_content, read_user_rules, PAC_FILE};

/// GitHub Releases API 地址。
///
/// 留空表示功能隐藏；填 `https://api.github.com/repos/<owner>/<repo>/releases` 即启用。
pub const RELEASE_FEED_URL: &str =
    "https://api.github.com/repos/TCrazylion/ss-rust/releases";

/// 发布源 JSON 的最大抓取体积（10 MiB）。
pub const RELEASES_MAX_BYTES: u64 = 10 * 1024 * 1024;

/// 更新检查功能是否已启用。
pub fn update_check_enabled() -> bool {
    !RELEASE_FEED_URL.trim().is_empty()
}

/// 解析版本号为四段数字 `[major, minor, patch, revision]`。
///
/// 规则：去掉首尾空白；允许去掉**一个**前导 `v` / `V`；按 `.` 切分为 1–4 段，
/// 每段必须非空且全为 ASCII 数字并能放入 `u32`；不足四段尾部补 0；其余一律返回 `None`。
pub fn parse_version(s: &str) -> Option<[u32; 4]> {
    let trimmed = s.trim();
    let body = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    if body.is_empty() {
        return None;
    }
    let mut parts = [0u32; 4];
    for (count, seg) in body.split('.').enumerate() {
        if count >= 4 || seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        parts[count] = seg.parse::<u32>().ok()?;
    }
    Some(parts)
}

/// 两个版本号的先后关系。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionOrder {
    Older,
    Same,
    Newer,
}

/// 逐段比较 `saved` 与 `current`。
///
/// - `current` 解析不了 → [`VersionOrder::Same`]（实际不会发生，通常为编译期常量）。
/// - `saved` 解析不了 → [`VersionOrder::Older`]（视为更旧，触发一次迁移）。
pub fn compare_versions(saved: &str, current: &str) -> VersionOrder {
    let Some(cur) = parse_version(current) else {
        return VersionOrder::Same;
    };
    let Some(old) = parse_version(saved) else {
        return VersionOrder::Older;
    };
    match old.cmp(&cur) {
        Ordering::Less => VersionOrder::Older,
        Ordering::Equal => VersionOrder::Same,
        Ordering::Greater => VersionOrder::Newer,
    }
}

/// GitHub Release 条目。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub tag_name: String,
    pub prerelease: bool,
    pub body: String,
    pub assets: Vec<ReleaseAsset>,
}

/// Release 附件条目。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub url: String,
    pub size: Option<u64>,
}

/// 更新检查结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheck {
    UpToDate,
    Available(Box<Release>),
}

/// 更新检查错误（结构化，不带面向用户的自然语言文案）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UpdateCheckError {
    #[error("update check is disabled")]
    Disabled,
    #[error("fetch failed: {0}")]
    Fetch(#[from] FetchError),
    #[error("bad release feed: {0}")]
    BadFeed(String),
}

fn parse_releases_feed(raw: &[u8]) -> Result<Vec<Release>, UpdateCheckError> {
    let value: serde_json::Value = serde_json::from_slice(raw)
        .map_err(|e| UpdateCheckError::BadFeed(format!("invalid json: {e}")))?;
    let Some(items) = value.as_array() else {
        return Err(UpdateCheckError::BadFeed(
            "top-level JSON value must be an array".to_string(),
        ));
    };

    let mut releases = Vec::with_capacity(items.len());
    for item in items {
        let Some(tag_name) = item.get("tag_name").and_then(|v| v.as_str()) else {
            continue;
        };
        let prerelease = item
            .get("prerelease")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let body = item
            .get("body")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let assets = item
            .get("assets")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|a| {
                        let name = a.get("name")?.as_str()?.to_string();
                        let url = a.get("browser_download_url")?.as_str()?.to_string();
                        let size = a.get("size").and_then(|v| v.as_u64());
                        Some(ReleaseAsset { name, url, size })
                    })
                    .collect()
            })
            .unwrap_or_default();
        releases.push(Release {
            tag_name: tag_name.to_string(),
            prerelease,
            body,
            assets,
        });
    }
    Ok(releases)
}

/// 向 `feed_url` 拉取发布列表并检查是否存在可更新版本。
pub async fn check_for_update(
    fetcher: &Fetcher,
    feed_url: &str,
    current_version: &str,
    skipped_tag: &str,
    include_prerelease: bool,
) -> Result<UpdateCheck, UpdateCheckError> {
    if feed_url.trim().is_empty() {
        return Err(UpdateCheckError::Disabled);
    }
    let raw = fetcher.fetch(feed_url, RELEASES_MAX_BYTES).await?;
    let releases = parse_releases_feed(&raw)?;
    let skipped = skipped_tag.trim();

    for release in releases {
        let tag = release.tag_name.trim();
        if !skipped.is_empty() && tag == skipped {
            return Ok(UpdateCheck::UpToDate);
        }
        if parse_version(tag).is_none() {
            continue;
        }
        if compare_versions(tag, current_version) == VersionOrder::Newer
            && (!release.prerelease || include_prerelease)
        {
            return Ok(UpdateCheck::Available(Box::new(release)));
        }
    }

    Ok(UpdateCheck::UpToDate)
}

/// 返回发布中第一个以 `.zip` 结尾（不区分大小写）的附件。
pub fn zip_asset(release: &Release) -> Option<&ReleaseAsset> {
    release
        .assets
        .iter()
        .find(|a| a.name.to_ascii_lowercase().ends_with(".zip"))
}

/// 更新下载临时目录：`dir/ss_win_temp`。
pub fn temp_dir(dir: &Path) -> PathBuf {
    dir.join("ss_win_temp")
}

/// 将发布附件下载到 `dir/ss_win_temp/<name>`，返回落盘后的完整路径。
pub async fn download_asset(
    fetcher: &Fetcher,
    dir: &Path,
    asset: &ReleaseAsset,
) -> anyhow::Result<PathBuf> {
    let name = asset.name.trim();
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
    {
        anyhow::bail!("invalid asset filename: {:?}", asset.name);
    }

    let data = fetcher.fetch(&asset.url, UPDATE_MAX_BYTES).await?;
    let dest_dir = temp_dir(dir);
    std::fs::create_dir_all(&dest_dir)?;
    let dest = dest_dir.join(name);
    std::fs::write(&dest, &data)?;
    Ok(dest)
}

/// 升级后首次启动时对 `pac.txt` 的迁移结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacMigration {
    NotNeeded,
    Regenerated,
    KeptCustom,
}

/// 版本升级后按需重建标准 `pac.txt`；自定义 `pac.txt` 任何情况下都不会被删除。
pub fn migrate_pac_on_version_change(
    dir: &Path,
    cfg: &GuiConfig,
    saved_version: &str,
) -> PacMigration {
    if compare_versions(saved_version, crate::CONFIG_VERSION) != VersionOrder::Older {
        return PacMigration::NotNeeded;
    }
    if !cfg.regeneratePacOnUpdate {
        return PacMigration::NotNeeded;
    }
    let pac_path = dir.join(PAC_FILE);
    if !pac_path.exists() {
        return PacMigration::NotNeeded;
    }

    let expected = generate_pac_content(&read_user_rules(dir));
    let actual = match std::fs::read_to_string(&pac_path) {
        Ok(content) => content,
        Err(err) => {
            tracing::info!(
                error = %err,
                "failed to read pac.txt during version migration; keeping existing file"
            );
            return PacMigration::KeptCustom;
        }
    };
    if actual != expected {
        tracing::info!(
            saved_version = %saved_version,
            current_version = %crate::CONFIG_VERSION,
            "pac.txt has custom content; keeping it during version migration"
        );
        return PacMigration::KeptCustom;
    }

    match std::fs::remove_file(&pac_path) {
        Ok(()) => {
            tracing::info!(
                saved_version = %saved_version,
                current_version = %crate::CONFIG_VERSION,
                "removed standard pac.txt for regeneration after version upgrade"
            );
            PacMigration::Regenerated
        }
        Err(err) => {
            tracing::warn!(
                error = %err,
                "failed to remove standard pac.txt during version migration; keeping file"
            );
            PacMigration::KeptCustom
        }
    }
}

// ===== 自动更新安装 =====
//
// 与上面的「检查更新」互不依赖的纯逻辑：从发布包解出程序、暂存到 `<exe>.new`、
// 用 `<exe>.old` 备份换名顶替、清理旧备份、等旧进程退出、启动新实例。
// 发布包字节来自网络，因此 [`read_zip_entry`] 对任意输入只返回 `Ok` / `Err`，不 panic。

const EOCD_SIG: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
const CENTRAL_SIG: u32 = 0x0201_4b50;
const LOCAL_SIG: u32 = 0x0403_4b50;
const DEFLATE_METHOD: u16 = 8;

/// 从发布包字节里取出名为 `name` 的条目；只认 deflate（压缩方法 8）。
pub fn read_zip_entry(zip: &[u8], name: &str) -> anyhow::Result<Vec<u8>> {
    // 1. EOCD（End Of Central Directory）：固定 22 字节 + 尾部注释最长 65_535 字节，
    //    所以从 `len - 22` 起向文件头方向回看，最多 65_557 字节。
    if zip.len() < 22 {
        anyhow::bail!("zip too short for end-of-central-directory: {} bytes", zip.len());
    }
    let lowest = zip.len().saturating_sub(65_557);
    let mut eocd = None;
    let mut pos = zip.len() - 22;
    loop {
        if zip.get(pos..pos + 4) == Some(&EOCD_SIG) {
            eocd = Some(pos);
            break;
        }
        if pos == lowest {
            break;
        }
        pos -= 1;
    }
    let Some(eocd) = eocd else {
        anyhow::bail!("end-of-central-directory signature not found");
    };

    // 2. 条目总数（偏移 10）与中央目录起始偏移（偏移 16）；0xFFFF* 占位即 zip64，不认。
    let total_entries = read_u16_le(zip, eocd + 10)?;
    let cd_offset = read_u32_le(zip, eocd + 16)?;
    if total_entries == 0xFFFF || cd_offset == 0xFFFF_FFFF {
        anyhow::bail!("zip64 archives are not supported");
    }

    // 3. 逐条读中央目录（每条固定 46 字节头 + 文件名 + 扩展字段 + 注释）。
    let mut cursor = cd_offset as usize;
    for _ in 0..total_entries {
        if read_u32_le(zip, cursor)? != CENTRAL_SIG {
            anyhow::bail!("bad central-directory signature at offset {cursor}");
        }
        let flags = read_u16_le(zip, cursor + 8)?;
        if flags & 0x0001 != 0 {
            anyhow::bail!("encrypted entries are not supported");
        }
        let method = read_u16_le(zip, cursor + 10)?;
        if method != DEFLATE_METHOD {
            anyhow::bail!("unsupported compression method {method} (only deflate/{DEFLATE_METHOD})");
        }
        let crc32 = read_u32_le(zip, cursor + 16)?;
        let compressed_size = read_u32_le(zip, cursor + 20)?;
        let uncompressed_size = read_u32_le(zip, cursor + 24)?;
        if crc32 == 0xFFFF_FFFF || compressed_size == 0xFFFF_FFFF || uncompressed_size == 0xFFFF_FFFF
        {
            anyhow::bail!("zip64 sizes are not supported");
        }
        let name_len = read_u16_le(zip, cursor + 28)? as usize;
        let extra_len = read_u16_le(zip, cursor + 30)? as usize;
        let comment_len = read_u16_le(zip, cursor + 32)? as usize;
        let local_offset = read_u32_le(zip, cursor + 42)? as usize;
        let name_end = cursor
            .checked_add(46 + name_len)
            .ok_or_else(|| anyhow::anyhow!("central-directory entry overflows"))?;
        let name_bytes = zip
            .get(cursor + 46..name_end)
            .ok_or_else(|| anyhow::anyhow!("central-directory name out of bounds"))?;
        let entry_name = std::str::from_utf8(name_bytes)
            .map_err(|_| anyhow::anyhow!("central-directory name is not UTF-8"))?;
        if entry_name == name {
            return inflate_entry(zip, local_offset, crc32, compressed_size, uncompressed_size);
        }
        cursor = name_end + extra_len + comment_len;
    }
    anyhow::bail!("entry {name:?} not found in the archive")
}

/// 按中央目录的记录解压单个条目：读本地头定位数据，inflate 后核对长度与 CRC32。
fn inflate_entry(
    zip: &[u8],
    local_offset: usize,
    crc32: u32,
    compressed_size: u32,
    uncompressed_size: u32,
) -> anyhow::Result<Vec<u8>> {
    // 4. 本地头固定 30 字节：签名 + 文件名长度（偏移 26）+ 扩展字段长度（偏移 28）；
    //    数据起点 = 本地头偏移 + 30 + 名长 + 扩展长，长度取中央目录的压缩后长度。
    if read_u32_le(zip, local_offset)? != LOCAL_SIG {
        anyhow::bail!("bad local-header signature at offset {local_offset}");
    }
    let name_len = read_u16_le(zip, local_offset + 26)? as usize;
    let extra_len = read_u16_le(zip, local_offset + 28)? as usize;
    let data_start = local_offset
        .checked_add(30 + name_len + extra_len)
        .ok_or_else(|| anyhow::anyhow!("local-header data offset overflows"))?;
    let data_end = data_start
        .checked_add(compressed_size as usize)
        .ok_or_else(|| anyhow::anyhow!("compressed size overflows"))?;
    let compressed = zip
        .get(data_start..data_end)
        .ok_or_else(|| anyhow::anyhow!("compressed data out of bounds"))?;

    // 5. inflate 并核对解压后长度与 CRC32。
    use std::io::Read;
    let mut out = Vec::new();
    flate2::read::DeflateDecoder::new(compressed)
        .take(uncompressed_size as u64)
        .read_to_end(&mut out)
        .map_err(|e| anyhow::anyhow!("deflate decompression failed: {e}"))?;
    if out.len() != uncompressed_size as usize {
        anyhow::bail!(
            "decompressed length {} != expected {uncompressed_size}",
            out.len()
        );
    }
    let mut crc = flate2::Crc::new();
    crc.update(&out);
    if crc.sum() != crc32 {
        anyhow::bail!("crc32 mismatch: got {:08x}, expected {crc32:08x}", crc.sum());
    }
    Ok(out)
}

/// 小端读 `u16`；越界（zip 被截断）返回 `Err`。
fn read_u16_le(buf: &[u8], offset: usize) -> anyhow::Result<u16> {
    match buf
        .get(offset..offset + 2)
        .and_then(|b| <[u8; 2]>::try_from(b).ok())
    {
        Some(b) => Ok(u16::from_le_bytes(b)),
        None => anyhow::bail!("zip truncated at offset {offset}"),
    }
}

/// 小端读 `u32`；越界（zip 被截断）返回 `Err`。
fn read_u32_le(buf: &[u8], offset: usize) -> anyhow::Result<u32> {
    match buf
        .get(offset..offset + 4)
        .and_then(|b| <[u8; 4]>::try_from(b).ok())
    {
        Some(b) => Ok(u32::from_le_bytes(b)),
        None => anyhow::bail!("zip truncated at offset {offset}"),
    }
}

/// 新实例等旧实例退出的上限。
pub const RELAUNCH_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// 等 `pid` 对应的进程退出。进程已退出、不存在或打不开句柄都返回 true
/// （当作已退出，交给后面的单实例检查兜底）；等超时返回 false。
pub fn wait_for_process_exit(pid: u32, timeout: std::time::Duration) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
    };

    // WaitForSingleObject 的毫秒参数是 u32（INFINITE = u32::MAX），留 1 毫秒余量不上探。
    let millis = timeout.as_millis().min((u32::MAX - 1) as u128) as u32;
    // SAFETY：三个调用都只围绕这一只句柄，无并发借用；失败路径返回空句柄已先行处理。
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        return true;
    }
    let exited = unsafe { WaitForSingleObject(handle, millis) } == WAIT_OBJECT_0;
    unsafe { CloseHandle(handle) };
    exited
}

/// 备份文件路径：在 `exe` 路径后面接 `.old`（`ss-rust.exe` → `ss-rust.exe.old`）。
pub fn backup_path(exe: &Path) -> PathBuf {
    let mut name = exe.as_os_str().to_os_string();
    name.push(".old");
    PathBuf::from(name)
}

/// 从 `zip_path` 取出与 `exe` 同名的条目，写到 `exe` 旁边的 `<exe>.new`，返回这个路径。
pub fn stage_update(zip_path: &Path, exe: &Path) -> anyhow::Result<PathBuf> {
    let zip_bytes = std::fs::read(zip_path)?;
    let exe_name = exe
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("exe path has no file name: {exe:?}"))?;
    let image = read_zip_entry(&zip_bytes, exe_name.to_string_lossy().as_ref())?;
    let mut staged_name = exe_name.to_os_string();
    staged_name.push(".new");
    let staged = exe.with_file_name(staged_name);
    std::fs::write(&staged, &image)?;
    Ok(staged)
}

/// 运行中的 `exe` 改名为 `<exe>.old`，`staged` 顶上 `exe` 的原名。
/// 第二步失败就把备份改回原名，再返回错误。
pub fn activate_update(exe: &Path, staged: &Path) -> std::io::Result<()> {
    let backup = backup_path(exe);
    // 上次升级若残留了备份，这里顺手清掉；不存在或被占用都不影响本次流程。
    let _ = std::fs::remove_file(&backup);
    std::fs::rename(exe, &backup)?;
    if let Err(err) = std::fs::rename(staged, exe) {
        // 新版顶不上去时把备份改回原名：exe 路径上必须始终留有可启动的程序。
        let _ = std::fs::rename(&backup, exe);
        return Err(err);
    }
    Ok(())
}

/// 删除 `<exe>.old`。文件不存在或仍被占用都静默返回。
pub fn remove_stale_backup(exe: &Path) {
    let _ = std::fs::remove_file(backup_path(exe));
}

/// 以 `exe --after-pid <wait_pid>` 启动新实例，工作目录 = working_dir()，
/// 带 CREATE_NO_WINDOW；返回新进程 pid。
pub fn launch_replacement(exe: &Path, wait_pid: u32) -> std::io::Result<u32> {
    use std::os::windows::process::CommandExt;
    let child = std::process::Command::new(exe)
        .arg("--after-pid")
        .arg(wait_pid.to_string())
        .current_dir(crate::working_dir())
        .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
        .spawn()?;
    Ok(child.id())
}
