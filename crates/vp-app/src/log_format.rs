//! `vp-app` の 1 行 KDL v2 ログ formatter（`vp_paths::kdl_log` 準拠）。

use std::fmt;

use tracing::{Event, Subscriber};
use tracing_subscriber::fmt::FmtContext;
use tracing_subscriber::fmt::FormatEvent;
use tracing_subscriber::fmt::FormatFields;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::registry::LookupSpan;
use vp_paths::kdl_log::{
    format_kdl_bool, format_kdl_f64, is_reserved_header_key, kdl_string, write_kdl_prop,
    write_kdl_str_prop, write_kdl_string,
};

pub struct KdlFormatter;

impl<S, N> FormatEvent<S, N> for KdlFormatter
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        _ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let meta = event.metadata();
        let level = match *meta.level() {
            tracing::Level::ERROR => "error",
            tracing::Level::WARN => "warn",
            tracing::Level::INFO => "info",
            tracing::Level::DEBUG => "debug",
            tracing::Level::TRACE => "trace",
        };
        let ts = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        write!(writer, "{level} ts=")?;
        write_kdl_string(&mut writer, &ts)?;
        write!(writer, " service=\"vp-app\" target=")?;
        write_kdl_string(&mut writer, meta.target())?;

        let mut visitor = KdlVisitor {
            writer: &mut writer,
            message: None,
            error: None,
        };
        event.record(&mut visitor);
        if let Some(e) = visitor.error {
            return Err(e);
        }
        if let Some(msg) = visitor.message {
            write!(writer, " ")?;
            write_kdl_string(&mut writer, &msg)?;
        }
        writeln!(writer)
    }
}

struct KdlVisitor<'a, 'w> {
    writer: &'a mut Writer<'w>,
    message: Option<String>,
    error: Option<fmt::Error>,
}

impl tracing::field::Visit for KdlVisitor<'_, '_> {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if self.error.is_some() {
            return;
        }
        if field.name() == "message" {
            self.message = Some(value.to_string());
            return;
        }
        if is_reserved_header_key(field.name()) {
            return;
        }
        if let Err(e) = write_kdl_str_prop(self.writer, field.name(), value) {
            self.error = Some(e);
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
        if self.error.is_some() {
            return;
        }
        let s = format!("{value:?}");
        if field.name() == "message" {
            self.message = Some(s);
            return;
        }
        if is_reserved_header_key(field.name()) {
            return;
        }
        if let Err(e) = write_kdl_prop(self.writer, field.name(), &kdl_string(&s)) {
            self.error = Some(e);
        }
    }

    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        if self.error.is_some() || is_reserved_header_key(field.name()) {
            return;
        }
        if let Err(e) = write_kdl_prop(self.writer, field.name(), &value.to_string()) {
            self.error = Some(e);
        }
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        if self.error.is_some() || is_reserved_header_key(field.name()) {
            return;
        }
        if let Err(e) = write_kdl_prop(self.writer, field.name(), &value.to_string()) {
            self.error = Some(e);
        }
    }

    fn record_f64(&mut self, field: &tracing::field::Field, value: f64) {
        if self.error.is_some() || is_reserved_header_key(field.name()) {
            return;
        }
        if let Err(e) = write_kdl_prop(self.writer, field.name(), &format_kdl_f64(value)) {
            self.error = Some(e);
        }
    }

    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        if self.error.is_some() || is_reserved_header_key(field.name()) {
            return;
        }
        if let Err(e) = write_kdl_prop(self.writer, field.name(), format_kdl_bool(value)) {
            self.error = Some(e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kdl_formatter_emits_valid_kdl_v2_with_service_and_bools() {
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .event_format(KdlFormatter)
            .with_writer(|| {
                // Capture output into a thread-local buffer.
                BufWriter
            })
            .finish();
        struct BufWriter;
        thread_local! {
            static BUF: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        impl std::io::Write for BufWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                BUF.with(|b| b.borrow_mut().extend_from_slice(buf));
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        BUF.with(|b| b.borrow_mut().clear());
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(
                ok = true,
                retried = false,
                elapsed_ms = 7,
                "vp-app test \"msg\""
            );
        });
        let raw = BUF.with(|b| String::from_utf8(b.borrow().clone()).unwrap());
        let doc = club_kdl::Document::parse(raw.trim())
            .unwrap_or_else(|e| panic!("invalid KDL v2: {raw}\nerr={e}"));
        let node = doc.nodes().first().expect("1 node");
        assert_eq!(node.name(), "info");
        assert_eq!(
            node.prop("service").and_then(|v| v.as_string()),
            Some("vp-app")
        );
        assert_eq!(node.prop("ok").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(node.prop("retried").and_then(|v| v.as_bool()), Some(false));
        assert_eq!(
            node.prop("elapsed_ms").and_then(|v| v.as_integer()),
            Some(7)
        );
    }
}
