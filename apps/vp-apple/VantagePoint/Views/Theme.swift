import CreoUI
import SwiftUI

struct ThemeOption: Identifiable {
    let theme: CreoTheme
    let label: String
    let scheme: ColorScheme
    var id: String { theme.id }

    static let all: [ThemeOption] = [
        .init(theme: .mintDark, label: "Mint Dark", scheme: .dark), .init(theme: .mintLight, label: "Mint Light", scheme: .light),
        .init(theme: .soraDark, label: "Sora Dark", scheme: .dark), .init(theme: .soraLight, label: "Sora Light", scheme: .light),
        .init(theme: .oldschoolDark, label: "OldSchool Dark", scheme: .dark), .init(theme: .oldschoolLight, label: "OldSchool Light", scheme: .light),
        .init(theme: .contrastDark, label: "Contrast Dark", scheme: .dark), .init(theme: .contrastLight, label: "Contrast Light", scheme: .light),
        .init(theme: .ichimiDark, label: "Ichimi Dark", scheme: .dark), .init(theme: .ichimiLight, label: "Ichimi Light", scheme: .light),
        .init(theme: .taleDark, label: "Tale Dark", scheme: .dark), .init(theme: .taleLight, label: "Tale Light", scheme: .light),
    ]

    static func find(_ id: String) -> ThemeOption { all.first { $0.id == id } ?? all[0] }
}

extension CreoTheme {
    /// Board の HTML が使う変数。名前は vp-app の `theme_css_variables` と同じ。
    func cssVariables(in environment: EnvironmentValues) -> String {
        [
            ("surface-bg-base", surfaceBgBase), ("surface-bg-subtle", surfaceBgSubtle), ("surface-bg-emphasis", surfaceBgEmphasis),
            ("surface-surface", surfaceSurface), ("surface-border", surfaceBorder), ("surface-border-subtle", surfaceBorderSubtle),
            ("text-primary", textPrimary), ("text-secondary", textSecondary), ("text-tertiary", textTertiary),
            ("brand-primary", brandPrimary), ("brand-primary-subtle", brandPrimarySubtle),
            ("semantic-info", semanticInfo), ("semantic-success", semanticSuccess), ("semantic-warning", semanticWarning), ("semantic-error", semanticError),
        ].map { name, color in
            let c = color.resolve(in: environment)
            return "--color-\(name):rgba(\(Int((c.red * 255).rounded())),\(Int((c.green * 255).rounded())),\(Int((c.blue * 255).rounded())),\(c.opacity));"
        }.joined()
    }
}
