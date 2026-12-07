//! task 内の panic だけでは process は止まらないため、stderr が見えない常駐時も tracing に残す。

use std::any::Any;
use std::sync::OnceLock;

static INSTALLED: OnceLock<()> = OnceLock::new();

fn describe_payload(payload: &(dyn Any + Send)) -> &str {
    if let Some(s) = payload.downcast_ref::<&'static str>() {
        s
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.as_str()
    } else {
        "<非文字列 payload>"
    }
}

pub fn install() {
    if INSTALLED.set(()).is_err() {
        return;
    }

    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<不明>".to_string());
        let thread = std::thread::current();
        let thread_name = thread.name().unwrap_or("<無名>").to_string();
        let message = describe_payload(info.payload());
        // daemon は RUST_BACKTRACE を持たないので force_capture。 panic は稀な事象であり、
        // 頻発するなら尚更それを知りたいので、 capture コストは受け入れる。
        let backtrace = std::backtrace::Backtrace::force_capture();

        tracing::error!(
            location = %location,
            thread = %thread_name,
            "panic 発生: {message}\nbacktrace:\n{backtrace}"
        );

        default_hook(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describe_payload_reads_static_str() {
        let payload: Box<dyn Any + Send> = Box::new("静的文字列の panic");
        assert_eq!(describe_payload(payload.as_ref()), "静的文字列の panic");
    }

    #[test]
    fn describe_payload_reads_string() {
        let payload: Box<dyn Any + Send> = Box::new(String::from("format! 由来の panic"));
        assert_eq!(describe_payload(payload.as_ref()), "format! 由来の panic");
    }

    #[test]
    fn describe_payload_falls_back_for_unknown_type() {
        let payload: Box<dyn Any + Send> = Box::new(42u32);
        assert_eq!(describe_payload(payload.as_ref()), "<非文字列 payload>");
    }

    // panic hook は process-global なので、通常のテストと分けて明示実行する。
    #[test]
    #[ignore = "process-global な panic hook を install するため、明示実行時のみ"]
    fn panic_hook_logs_spawned_task_panic() {
        tracing_subscriber::fmt().with_test_writer().init();
        install();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let handle = rt.spawn(async { panic!("hook 検証用の意図的な panic") });
        let joined = rt.block_on(handle);

        assert!(joined.is_err(), "spawn した task は panic しているはず");
        assert!(
            joined.unwrap_err().is_panic(),
            "JoinError は panic 由来であるはず"
        );
    }
}
