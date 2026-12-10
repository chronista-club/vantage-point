fn main() {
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
