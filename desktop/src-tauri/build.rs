fn main() {
  // 自定义命令声明:为每个命令自动生成 allow-<cmd>/deny-<cmd> 权限,
  // 供 capabilities 引用(主窗口加载 127.0.0.1 远程 URL,IPC 走 ACL 校验)
  tauri_build::try_build(
    tauri_build::Attributes::new().app_manifest(
      tauri_build::AppManifest::new().commands(&[
        "capture_screenshot",
        "show_card",
        "focus_main",
        "hide_card",
        "ptt_start",
        "ptt_stop",
      ]),
    ),
  )
  .expect("failed to run tauri_build");
  // sidecar 目录名带 target triple(scripts/build-sidecar.sh 的产物命名)
  println!("cargo:rustc-env=TARGET_TRIPLE={}", std::env::var("TARGET").unwrap());
}
