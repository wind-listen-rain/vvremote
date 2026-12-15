//! 无界面模式的临时覆盖项（服务器、分辨率、码率、自动降画质……）只在这次运行中生效：
//! 运行中对设置的其它修改照常写回文件，但覆盖项不落盘，之后的图形界面看到的还是原来的设置。

use std::path::PathBuf;

use vv_desktop::core::settings::{BitrateMode, Resolution, Settings, SettingsStore};
use vv_desktop::core::{Core, CoreConfig};

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn temporary_overrides_never_reach_the_settings_file() {
    let dir = TempDir(std::env::temp_dir().join(format!("vvd-ovr-{:016x}", rand::random::<u64>())));
    let store = SettingsStore::new(&dir.0);
    let mut saved = Settings {
        server: "http://10.0.0.1:7843".into(),
        device_name: "书房电脑".into(),
        setup_done: true,
        auto_lower_quality: true,
        ..Default::default()
    };
    saved.remember("123456789", "公司电脑", 1);
    store.save(&saved).unwrap();

    let core = Core::new(
        tokio::runtime::Handle::current(),
        CoreConfig::new(dir.0.clone()),
    );
    // 像 `--headless connect --server … --name … --resolution 720p --bitrate 3 --no-auto-lower` 那样覆盖。
    let mut tmp = core.settings();
    tmp.server = "http://192.0.2.9:7843".into();
    tmp.device_name = "临时名字".into();
    tmp.stream.resolution = Resolution::P720;
    tmp.stream.bitrate = BitrateMode::Fixed { mbps: 3 };
    tmp.auto_lower_quality = false;
    core.use_settings_temporarily(tmp.clone());
    assert_eq!(core.settings(), tmp);
    assert_eq!(core.state().device_name, "临时名字");

    // 运行中修改设置（这里用改名；连接时记住电脑、测速结果、编码器都走同一条路）。
    core.rename_host("123456789", "办公室");
    let on_disk = store.load();
    assert_eq!(
        on_disk.remembered("123456789").unwrap().display_name(),
        "办公室"
    );
    assert_eq!(on_disk.server, saved.server);
    assert_eq!(on_disk.device_name, saved.device_name);
    assert_eq!(on_disk.stream, saved.stream);
    assert!(on_disk.auto_lower_quality);
    // 这次运行里照样用临时设置，并且也看得到刚才的修改。
    let now = core.settings();
    assert_eq!(now.server, tmp.server);
    assert!(!now.auto_lower_quality);
    assert_eq!(
        now.remembered("123456789").unwrap().display_name(),
        "办公室"
    );

    // 再覆盖一次（不会把第一次的覆盖项当成文件里的设置）。
    let mut tmp2 = core.settings();
    tmp2.stream.fps = 30;
    core.use_settings_temporarily(tmp2);
    core.forget_host("123456789");
    let on_disk = store.load();
    assert!(on_disk.remembered.is_empty());
    assert_eq!(on_disk.server, saved.server);
    assert_eq!(on_disk.stream, saved.stream);

    // 界面的“保存”是整份替换：之后不再有临时设置，写什么就是什么。
    let mut gui = core.settings();
    gui.server = "http://10.0.0.2:7843".into();
    core.save_settings(gui.clone()).unwrap();
    assert_eq!(store.load(), gui);
    core.rename_host("999999999", "无此电脑");
    assert_eq!(store.load(), gui);
}
