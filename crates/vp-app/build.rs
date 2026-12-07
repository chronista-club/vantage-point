fn main() {
    // assets/*.bundle.js と xterm.css は生成物。不在時は include_str! の不可解なエラーより先に生成手順を出して止める。
    for bundle in [
        "assets/editor-host.bundle.js",
        "assets/sidebar.bundle.js",
        "assets/xterm.css",
    ] {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(bundle);
        assert!(
            path.exists(),
            "webview bundle が未生成です: {bundle}\n\
             先に `mise run app:bundle`（または crates/vp-app/webview で \
             `bun install --frozen-lockfile && bun run build`）を実行してください。"
        );
        println!("cargo:rerun-if-changed={bundle}");
    }

    // target 判定は cfg block の中で行う。外に出すと非 windows で return; が関数末尾になり、mac CI でだけ clippy::needless_return が出る。
    #[cfg(windows)]
    {
        // build.rs 内の `cfg!(windows)` は **host** を指してしまうので、 target を見る。
        let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
        if target_os != "windows" {
            return;
        }

        println!("cargo:rerun-if-changed=assets/icon.ico");

        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        res.set("ProductName", "Vantage Point");
        res.set(
            "FileDescription",
            "Vantage Point — AI native development environment",
        );
        res.set("CompanyName", "Chronista Club");
        res.set("OriginalFilename", "vp-app.exe");

        res.compile()
            .expect("Windows resource (icon + VersionInfo) の埋め込みに失敗");
    }
}
