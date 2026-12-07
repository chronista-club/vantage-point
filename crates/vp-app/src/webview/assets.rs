use std::borrow::Cow;
use wry::WebViewId;
use wry::http::{Request, Response};

pub fn lookup_asset(
    uri: &str,
    extra: &'static [(&'static str, &'static [u8], &'static str)],
) -> Option<(&'static [u8], &'static str)> {
    let path = uri.split("://").nth(1)?;
    extra
        .iter()
        .find(|(p, _, _)| *p == path)
        .map(|(_, b, c)| (*b, *c))
}

pub fn serve(
    _id: WebViewId,
    request: Request<Vec<u8>>,
    extra: &'static [(&'static str, &'static [u8], &'static str)],
) -> Response<Cow<'static, [u8]>> {
    let uri = request.uri().to_string();
    if let Some(path) = uri.strip_prefix("vp-asset://app/gear/") {
        let asset = super::gear::gear_root().and_then(|root| super::gear::read_asset(&root, path));
        return match asset {
            Some((bytes, content_type)) => Response::builder()
                .status(200)
                .header("Content-Type", content_type)
                .header("Access-Control-Allow-Origin", "*")
                .header("Cache-Control", "no-store")
                .body(Cow::Owned(bytes)),
            None => Response::builder().status(404).body(Cow::Borrowed(&[][..])),
        }
        .unwrap_or_else(|_| Response::new(Cow::Borrowed(&[][..])));
    }

    if let Ok(dir) = std::env::var("VP_WEBVIEW_DEV")
        && let Some(bytes) = dev_bundle_read(&uri, &dir)
    {
        return Response::builder()
            .status(200)
            .header("Content-Type", "application/javascript; charset=utf-8")
            .header("Access-Control-Allow-Origin", "*")
            .header("Cache-Control", "no-store")
            .body(Cow::Owned(bytes))
            .unwrap_or_else(|_| Response::new(Cow::Borrowed(&[][..])));
    }

    match lookup_asset(&uri, extra) {
        Some((bytes, content_type)) => {
            tracing::info!(
                target: "vp_app::asset",
                %uri,
                bytes = bytes.len(),
                %content_type,
                "HIT"
            );
            Response::builder()
                .status(200)
                .header("Content-Type", content_type)
                .header("Access-Control-Allow-Origin", "*")
                .body(Cow::Borrowed(bytes))
                .unwrap_or_else(|_| Response::new(Cow::Borrowed(&[][..])))
        }
        None => {
            tracing::warn!(target: "vp_app::asset", %uri, "MISS (404)");
            Response::builder()
                .status(404)
                .body(Cow::Borrowed(&[][..]))
                .unwrap_or_else(|_| Response::new(Cow::Borrowed(&[][..])))
        }
    }
}

fn dev_bundle_read(uri: &str, dev_dir: &str) -> Option<Vec<u8>> {
    let path = uri.split("://").nth(1)?;
    if !path.ends_with(".bundle.js") {
        return None;
    }
    let fname = path.rsplit('/').next().unwrap_or(path);
    let disk = std::path::Path::new(dev_dir).join(fname);
    match std::fs::read(&disk) {
        Ok(bytes) => {
            tracing::info!(
                target: "vp_app::asset",
                %uri, disk = %disk.display(), bytes = bytes.len(),
                "DEV disk-read (VP_WEBVIEW_DEV)"
            );
            Some(bytes)
        }
        Err(e) => {
            tracing::warn!(
                target: "vp_app::asset",
                %uri, disk = %disk.display(), error = %e,
                "DEV disk-read 失敗 → baked に fallback"
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_asset_resolves_extra() {
        const EXTRA: &[(&str, &[u8], &str)] = &[("app/test.html", b"<html>x</html>", "text/html")];
        let r = lookup_asset("vp-asset://app/test.html", EXTRA);
        assert!(r.is_some());
        let (bytes, ct) = r.unwrap();
        assert_eq!(bytes, b"<html>x</html>");
        assert_eq!(ct, "text/html");

        assert_eq!(lookup_asset("vp-asset://app/unknown.html", EXTRA), None);
        assert_eq!(lookup_asset("garbage", EXTRA), None);
    }

    #[test]
    fn dev_bundle_read_reads_bundle_js_only() {
        let dir = std::env::temp_dir().join(format!("vp-webview-dev-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("editor-host.bundle.js"), b"console.log('dev')").unwrap();
        let dir_s = dir.to_string_lossy().into_owned();

        let hit = dev_bundle_read("vp-asset://app/editor-host.bundle.js", &dir_s);
        assert_eq!(hit.as_deref(), Some(b"console.log('dev')".as_slice()));

        assert_eq!(dev_bundle_read("vp-asset://app/index.html", &dir_s), None);

        assert_eq!(
            dev_bundle_read("vp-asset://app/sidebar.bundle.js", &dir_s),
            None
        );

        assert_eq!(dev_bundle_read("garbage.bundle.js", &dir_s), None);

        std::fs::remove_dir_all(&dir).ok();
    }
}
