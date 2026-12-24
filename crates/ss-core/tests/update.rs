//! 更新检查、附件下载与升级时 PAC 版本迁移的集成测试（全部使用本地 127.0.0.1 源站）。

mod common;

use ss_core::config::GuiConfig;
use ss_core::net::Fetcher;
use ss_core::pac::{touch_pac_files, PAC_FILE};
use ss_core::update::{
    check_for_update, compare_versions, download_asset, migrate_pac_on_version_change,
    parse_version, temp_dir, update_check_enabled, zip_asset, PacMigration, Release, ReleaseAsset,
    UpdateCheck, UpdateCheckError, VersionOrder, RELEASE_FEED_URL,
};

#[test]
fn t1_parse_version_cases() {
    assert_eq!(
        (
            parse_version("v1.2.3"),
            parse_version("1.2.3.4"),
            parse_version("ss-rust/0.1.0"),
            parse_version(""),
            parse_version("1.2.3-beta"),
        ),
        (Some([1, 2, 3, 0]), Some([1, 2, 3, 4]), None, None, None)
    );
}

#[test]
fn t2_compare_versions_cases() {
    assert_eq!(
        (
            compare_versions("0.1.9.9", "0.2.0.0"),
            compare_versions("0.2.0.0", "0.2.0.0"),
            compare_versions("ss-rust/0.1.0", "0.2.0.0"),
            compare_versions("0.3.0.0", "0.2.0.0"),
        ),
        (
            VersionOrder::Older,
            VersionOrder::Same,
            VersionOrder::Older,
            VersionOrder::Newer,
        )
    );
}

#[tokio::test]
async fn t3_check_for_update_release_selection() {
    let feed = r#"[
        {"tag_name": "v0.3.0", "prerelease": true, "body": "pre", "assets": []},
        {"tag_name": "0.2.0", "prerelease": false, "body": "cur", "assets": []},
        {"tag_name": "0.1.0", "prerelease": false, "body": "old", "assets": []}
    ]"#;
    let addr = common::start_static_http_origin(vec![("/releases".into(), feed.into())]).await;
    let url = format!("http://{addr}/releases");
    let fetcher = Fetcher::new(&GuiConfig::default(), None);

    let r1 = check_for_update(&fetcher, &url, "0.2.0", "", false).await.unwrap();
    let r2 = check_for_update(&fetcher, &url, "0.2.0", "", true).await.unwrap();
    let r3 = check_for_update(&fetcher, &url, "0.2.0", "v0.3.0", true).await.unwrap();
    let r4 = check_for_update(&fetcher, &url, "0.1.0", "", false).await.unwrap();

    let tag_of = |res: UpdateCheck| match res {
        UpdateCheck::UpToDate => None,
        UpdateCheck::Available(rel) => Some(rel.tag_name),
    };
    assert_eq!(
        (tag_of(r1), tag_of(r2), tag_of(r3), tag_of(r4)),
        (None, Some("v0.3.0".into()), None, Some("0.2.0".into()))
    );
}

#[tokio::test]
async fn t4_check_for_update_skips_unparseable_and_rejects_non_array() {
    let mixed = r#"[{"tag_name": "nightly-2026"}, {"tag_name": "0.3.0"}]"#;
    let obj = r#"{"message": "not an array"}"#;
    let addr = common::start_static_http_origin(vec![
        ("/mixed".into(), mixed.into()),
        ("/obj".into(), obj.into()),
    ])
    .await;
    let fetcher = Fetcher::new(&GuiConfig::default(), None);

    let ok_tag = match check_for_update(&fetcher, &format!("http://{addr}/mixed"), "0.2.0", "", false)
        .await
        .unwrap()
    {
        UpdateCheck::Available(r) => Some(r.tag_name),
        UpdateCheck::UpToDate => None,
    };
    let bad = check_for_update(&fetcher, &format!("http://{addr}/obj"), "0.2.0", "", false).await;

    assert_eq!(
        (ok_tag, matches!(bad, Err(UpdateCheckError::BadFeed(_)))),
        (Some("0.3.0".into()), true)
    );
}

#[tokio::test]
async fn t5_update_check_disabled_when_feed_empty() {
    let fetcher = Fetcher::new(&GuiConfig::default(), None);
    let res = check_for_update(&fetcher, "", "0.2.0", "", false).await;
    assert_eq!(
        (
            res,
            RELEASE_FEED_URL,
            update_check_enabled(),
        ),
        (
            Err(UpdateCheckError::Disabled),
            "https://api.github.com/repos/TCrazylion/ss-rust/releases",
            true,
        )
    );
}

#[tokio::test]
async fn t6_download_asset_and_zip_selection() {
    let payload = b"PK\x03\x04fake-zip-payload".to_vec();
    let addr = common::start_static_http_origin(vec![("/pkg.zip".into(), payload.clone())]).await;
    let url = format!("http://{addr}/pkg.zip");
    let fetcher = Fetcher::new(&GuiConfig::default(), None);
    let dir = tempfile::tempdir().unwrap();

    let asset = ReleaseAsset {
        name: "ss-rust-0.3.0.ZIP".into(),
        url: url.clone(),
        size: Some(payload.len() as u64),
    };
    let saved = download_asset(&fetcher, dir.path(), &asset).await.unwrap();
    assert_eq!(
        (saved.clone(), std::fs::read(&saved).unwrap()),
        (temp_dir(dir.path()).join("ss-rust-0.3.0.ZIP"), payload)
    );

    let bad_dir = tempfile::tempdir().unwrap();
    let bad_slash = ReleaseAsset {
        name: "sub/evil.zip".into(),
        url: url.clone(),
        size: None,
    };
    let bad_dotdot = ReleaseAsset {
        name: "..".into(),
        url,
        size: None,
    };
    let err1 = download_asset(&fetcher, bad_dir.path(), &bad_slash).await.is_err();
    let err2 = download_asset(&fetcher, bad_dir.path(), &bad_dotdot).await.is_err();
    assert_eq!((err1, err2, temp_dir(bad_dir.path()).exists()), (true, true, false));

    let release = Release {
        tag_name: "0.3.0".into(),
        prerelease: false,
        body: String::new(),
        assets: vec![
            ReleaseAsset {
                name: "checksums.txt".into(),
                url: "http://127.0.0.1/checksums.txt".into(),
                size: None,
            },
            asset.clone(),
        ],
    };
    assert_eq!(zip_asset(&release), Some(&asset));
}

#[test]
fn t7_migrate_pac_on_version_change_cases() {
    let cfg_on = GuiConfig {
        regeneratePacOnUpdate: true,
        ..Default::default()
    };
    let cfg_off = GuiConfig {
        regeneratePacOnUpdate: false,
        ..Default::default()
    };

    // 1. 旧版本更旧 + 开关开 + 标准 pac.txt → Regenerated 且文件消失
    let dir = tempfile::tempdir().unwrap();
    touch_pac_files(dir.path()).unwrap();
    let r_regen = migrate_pac_on_version_change(dir.path(), &cfg_on, "0.1.0.0");
    let gone_after_regen = !dir.path().join(PAC_FILE).exists();

    // 2. 同一目录换成自定义内容 → KeptCustom 且文件内容不变
    let custom = "function FindProxyForURL() { return 'DIRECT'; }\n";
    std::fs::write(dir.path().join(PAC_FILE), custom).unwrap();
    let r_custom = migrate_pac_on_version_change(dir.path(), &cfg_on, "0.1.0.0");
    let custom_intact = std::fs::read_to_string(dir.path().join(PAC_FILE)).unwrap() == custom;

    // 3. 版本相同 → NotNeeded（文件保留）
    std::fs::remove_file(dir.path().join(PAC_FILE)).unwrap();
    touch_pac_files(dir.path()).unwrap();
    let r_same = migrate_pac_on_version_change(dir.path(), &cfg_on, ss_core::CONFIG_VERSION);
    let kept_same = dir.path().join(PAC_FILE).exists();

    // 4. 开关关 → NotNeeded（文件保留）
    let r_off = migrate_pac_on_version_change(dir.path(), &cfg_off, "0.1.0.0");
    let kept_off = dir.path().join(PAC_FILE).exists();

    // 5. saved_version = "ss-rust/0.1.0" + 标准文件 → Regenerated 且文件消失
    let r_legacy = migrate_pac_on_version_change(dir.path(), &cfg_on, "ss-rust/0.1.0");
    let gone_legacy = !dir.path().join(PAC_FILE).exists();

    assert_eq!(
        (r_regen, r_custom, r_same, r_off, r_legacy),
        (
            PacMigration::Regenerated,
            PacMigration::KeptCustom,
            PacMigration::NotNeeded,
            PacMigration::NotNeeded,
            PacMigration::Regenerated,
        )
    );
    assert_eq!(
        (gone_after_regen, custom_intact, kept_same, kept_off, gone_legacy),
        (true, true, true, true, true)
    );
}

// ===== 自动更新安装（解包 / 暂存 / 替换 / 清理 / 等旧进程退出 / 启动新版）=====
// 只碰测试自建临时目录；需要「可运行的 exe」时一律复制系统 ping.exe，绝不碰真实安装。

use std::io::Write as _;
use std::os::windows::fs::OpenOptionsExt as _;
use std::os::windows::process::CommandExt as _;
use std::time::Duration;

use ss_core::update::{
    activate_update, backup_path, launch_replacement, read_zip_entry, remove_stale_backup,
    stage_update, wait_for_process_exit, RELAUNCH_WAIT,
};

const CREATE_NO_WINDOW: u32 = windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
const EXE_NAME: &str = "ss-rust.exe";

/// 手工拼 zip：本地头 + deflate 数据 + 中央目录 + EOCD，与发布包同构（无扩展字段、无注释）。
fn build_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, payload) in entries {
        let name_bytes = name.as_bytes();
        let mut crc = flate2::Crc::new();
        crc.update(payload);
        let crc32 = crc.sum();
        let mut compressed = Vec::new();
        let mut encoder =
            flate2::write::DeflateEncoder::new(&mut compressed, flate2::Compression::default());
        encoder.write_all(payload).unwrap();
        encoder.finish().unwrap();

        let local_offset = out.len() as u32;
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes()); // 本地头签名
        out.extend_from_slice(&20u16.to_le_bytes()); // 需要的版本
        out.extend_from_slice(&0u16.to_le_bytes()); // 通用标志
        out.extend_from_slice(&8u16.to_le_bytes()); // deflate
        out.extend_from_slice(&0u16.to_le_bytes()); // 修改时间
        out.extend_from_slice(&0u16.to_le_bytes()); // 修改日期
        out.extend_from_slice(&crc32.to_le_bytes());
        out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // 扩展字段长度
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&compressed);

        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes()); // 中央目录签名
        central.extend_from_slice(&20u16.to_le_bytes()); // 创建方版本
        central.extend_from_slice(&20u16.to_le_bytes()); // 需要的版本
        central.extend_from_slice(&0u16.to_le_bytes()); // 通用标志
        central.extend_from_slice(&8u16.to_le_bytes()); // deflate
        central.extend_from_slice(&0u16.to_le_bytes()); // 时间
        central.extend_from_slice(&0u16.to_le_bytes()); // 日期
        central.extend_from_slice(&crc32.to_le_bytes());
        central.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        central.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // 扩展字段长度
        central.extend_from_slice(&0u16.to_le_bytes()); // 注释长度
        central.extend_from_slice(&0u16.to_le_bytes()); // 起始盘号
        central.extend_from_slice(&0u16.to_le_bytes()); // 内部属性
        central.extend_from_slice(&0u32.to_le_bytes()); // 外部属性
        central.extend_from_slice(&local_offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }
    let cd_offset = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes()); // EOCD 签名
    out.extend_from_slice(&0u16.to_le_bytes()); // 本盘号
    out.extend_from_slice(&0u16.to_le_bytes()); // 中央目录所在盘
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // 注释长度
    out
}

/// 带标记的临时根目录（`<temp>/ss-rust-autoupdate-test-<测试名>-<纳秒>`），Drop 时按精确路径删自己。
struct TestDir(std::path::PathBuf);

impl TestDir {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("ss-rust-autoupdate-test-{tag}-{nanos}"));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn app(&self) -> std::path::PathBuf {
        self.0.join("app")
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 子进程收尾守卫：panic 时也 kill + wait，绝不按映像名杀进程。
struct ChildGuard(std::process::Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn system_ping_exe() -> std::path::PathBuf {
    std::env::var_os("SystemRoot")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("C:\\Windows"))
        .join("System32")
        .join("ping.exe")
}

/// 以 `-n 30 127.0.0.1`（约 29 秒）运行 `exe` 的副本，带 CREATE_NO_WINDOW。
fn spawn_ping_child(exe: &std::path::Path) -> std::process::Child {
    std::process::Command::new(exe)
        .args(["-n", "30", "127.0.0.1"])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .unwrap()
}

fn staged_path(exe: &std::path::Path) -> std::path::PathBuf {
    let mut name = exe.as_os_str().to_os_string();
    name.push(".new");
    std::path::PathBuf::from(name)
}

#[test]
fn t8_read_zip_entry_rejects_bad_archives() {
    let zip = build_zip(&[(EXE_NAME, b"new image")]);
    assert_eq!(read_zip_entry(&zip, EXE_NAME).unwrap(), b"new image".to_vec()); // Z1

    // Z3：单条目 zip 里压缩数据最后一个字节 = 总长 - EOCD(22) - 中央目录(46+名长) - 1
    let mut corrupt = zip.clone();
    let last_data_byte = corrupt.len() - 22 - (46 + EXE_NAME.len()) - 1;
    corrupt[last_data_byte] ^= 0xFF;
    assert!(read_zip_entry(&corrupt, EXE_NAME).is_err()); // Z3

    let license_only = build_zip(&[("LICENSE", b"fixture license\n")]);
    assert!(read_zip_entry(&license_only, EXE_NAME).is_err()); // Z4

    let mut truncated = zip;
    truncated.truncate(truncated.len() / 2);
    assert!(read_zip_entry(&truncated, EXE_NAME).is_err()); // Z6
}

#[test]
fn t9_read_zip_entry_reads_release_fixture() {
    let bytes = include_bytes!("fixtures/release.zip");
    assert_eq!(
        read_zip_entry(bytes, EXE_NAME).unwrap(),
        b"fixture-exe-bytes".to_vec()
    ); // Z5
}

#[test]
fn t10_stage_then_activate_swaps_image() {
    let dir = TestDir::new("s2");
    let app = dir.app();
    std::fs::create_dir_all(&app).unwrap();
    let exe = app.join(EXE_NAME);
    std::fs::write(&exe, b"old image").unwrap();
    let zip = app.join("update.zip");
    std::fs::write(&zip, build_zip(&[(EXE_NAME, b"new image")])).unwrap();

    let staged = stage_update(&zip, &exe).unwrap();
    activate_update(&exe, &staged).unwrap();
    assert_eq!(std::fs::read(&exe).unwrap(), b"new image".to_vec()); // S2
}

#[test]
fn t11_activate_failure_restores_old_image() {
    let dir = TestDir::new("s4");
    let app = dir.app();
    std::fs::create_dir_all(&app).unwrap();
    let exe = app.join(EXE_NAME);
    std::fs::write(&exe, b"old image").unwrap();
    let zip = app.join("update.zip");
    std::fs::write(&zip, build_zip(&[(EXE_NAME, b"new image")])).unwrap();
    let staged = stage_update(&zip, &exe).unwrap();

    // 独占打开 .new（share_mode(0)）让第二步 rename 失败
    let lock = std::fs::OpenOptions::new().read(true).share_mode(0).open(&staged).unwrap();
    let activated = activate_update(&exe, &staged);
    let old_intact = std::fs::read(&exe).unwrap() == b"old image".to_vec();
    let backup_gone = !backup_path(&exe).exists();
    assert_eq!((activated.is_err(), old_intact, backup_gone), (true, true, true)); // S4
    drop(lock);
}

#[test]
fn t12_activate_with_running_process_then_remove_backup() {
    let dir = TestDir::new("s3-s5");
    let app = dir.app();
    std::fs::create_dir_all(&app).unwrap();
    let exe = app.join(EXE_NAME);
    std::fs::copy(system_ping_exe(), &exe).unwrap();
    let mut child = ChildGuard(spawn_ping_child(&exe));
    let staged = staged_path(&exe);
    std::fs::write(&staged, b"new image").unwrap();

    assert!(child.0.try_wait().unwrap().is_none()); // S3：先确认子进程仍在运行
    assert!(activate_update(&exe, &staged).is_ok()); // S3：运行中的 exe 也能完成换名

    let _ = child.0.kill();
    child.0.wait().unwrap();
    remove_stale_backup(&exe);
    assert!(!backup_path(&exe).exists()); // S5
}

#[test]
fn t13_update_touches_only_its_own_files() {
    let dir = TestDir::new("s6");
    let app = dir.app();
    std::fs::create_dir_all(app.join("ss_win_temp")).unwrap();
    let exe = app.join(EXE_NAME);
    std::fs::write(&exe, b"old image").unwrap();
    let zip = app.join("update.zip");
    std::fs::write(&zip, build_zip(&[(EXE_NAME, b"new image")])).unwrap();
    let sentinels: [(&str, &[u8]); 4] = [
        ("gui-config.json", b"config-sentinel"),
        ("pac.txt", b"pac-sentinel"),
        ("user-rule.txt", b"user-rule-sentinel"),
        ("ss_win_temp/shadowsocks.log", b"log-sentinel"),
    ];
    for (rel, content) in &sentinels {
        std::fs::write(app.join(rel), content).unwrap();
    }

    let staged = stage_update(&zip, &exe).unwrap();
    activate_update(&exe, &staged).unwrap();
    remove_stale_backup(&exe);

    let all_intact = sentinels
        .iter()
        .all(|(rel, content)| &std::fs::read(app.join(rel)).unwrap()[..] == *content);
    assert!(all_intact); // S6：同目录用户文件一个都没动
}

#[test]
fn t14_wait_for_process_exit_cases() {
    assert!(wait_for_process_exit(4_000_000, RELAUNCH_WAIT)); // W1：不存在的 pid 视为已退出

    let dir = TestDir::new("w3");
    let app = dir.app();
    std::fs::create_dir_all(&app).unwrap();
    let exe = app.join(EXE_NAME);
    std::fs::copy(system_ping_exe(), &exe).unwrap();
    let child = ChildGuard(spawn_ping_child(&exe));
    assert!(!wait_for_process_exit(child.0.id(), Duration::from_millis(200))); // W3：运行中则超时
}

#[test]
fn t15_launch_replacement_exits_on_its_own() {
    let dir = TestDir::new("l1");
    let app = dir.app();
    std::fs::create_dir_all(&app).unwrap();
    let exe = app.join(EXE_NAME);
    std::fs::copy(system_ping_exe(), &exe).unwrap();

    let pid = launch_replacement(&exe, std::process::id()).unwrap();
    assert!(wait_for_process_exit(pid, Duration::from_secs(10))); // L1：副本不认识 --after-pid，自行退出
}
