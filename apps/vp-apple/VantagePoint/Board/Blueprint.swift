import Foundation

/// Board の HTML を、外と通信できない 1 枚の文書にする。
enum Blueprint {
    /// vp-app の `CONTENT_SECURITY_POLICY`（ui/board_pane.rs）と同じ。
    static let policy = "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; img-src data: blob:; font-src data:; connect-src 'none'; frame-src 'none'; object-src 'none'; base-uri 'none'; form-action 'none';"

    /// 方針を元の HTML より前に置く。後ろにある doctype や head は parser が読み飛ばし、方針は外せない。
    static func document(html: String, variables: String) -> String {
        """
        <!DOCTYPE html><html><head><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="\(policy)">\
        <meta name="viewport" content="width=device-width,initial-scale=1">\
        <style>:root{\(variables)}html{-webkit-text-size-adjust:100%}body{background:var(--color-surface-bg-base);color:var(--color-text-primary);font-family:-apple-system,sans-serif}img,svg{max-width:100%}</style>\
        \(html)
        """
    }
}
