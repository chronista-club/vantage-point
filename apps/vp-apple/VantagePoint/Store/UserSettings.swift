import Foundation
import Observation

/// 端末に残すユーザー設定。キー名・既定値・検証・保存は、ここだけが知っている。
@MainActor
@Observable
final class UserSettings {
    private enum Key {
        static let theme = "theme"
        static let showDemoWorld = "show-demo-world"
        static let hubAddress = "hub-address"
    }

    var themeID: String { didSet { defaults.set(themeID, forKey: Key.theme) } }
    /// 接続中の Demo World を閉じるのは `CockpitStore.setShowDemoWorld` の仕事。画面からはそちらを呼ぶ。
    var showDemoWorld: Bool { didSet { defaults.set(showDemoWorld, forKey: Key.showDemoWorld) } }
    private(set) var hubAddress: String

    @ObservationIgnored private let defaults: UserDefaults

    init(defaults: UserDefaults = .standard) {
        self.defaults = defaults
        themeID = ThemeOption.find(defaults.string(forKey: Key.theme) ?? "mint-dark").id
        // `bool(forKey:)` は未保存でも false を返す。初めて開いた人と審査員には必ず見せる。
        showDemoWorld = defaults.object(forKey: Key.showDemoWorld) == nil || defaults.bool(forKey: Key.showDemoWorld)
        hubAddress = defaults.string(forKey: Key.hubAddress) ?? HubDirectory.defaultAddress.description
    }

    /// 空なら既定へ戻す。形が不正なら、何も変えずに false。
    func setHubAddress(_ raw: String) -> Bool {
        let text = raw.trimmingCharacters(in: .whitespacesAndNewlines), standard = HubDirectory.defaultAddress
        if text.isEmpty || text == standard.description {
            hubAddress = standard.description
            defaults.removeObject(forKey: Key.hubAddress)
        } else {
            guard let address = HostPort(text, defaultPort: standard.port) else { return false }
            hubAddress = address.description
            defaults.set(hubAddress, forKey: Key.hubAddress)
        }
        return true
    }
}
