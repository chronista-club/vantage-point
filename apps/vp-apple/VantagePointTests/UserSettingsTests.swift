import Foundation
import Testing
@testable import VantagePoint

@MainActor
@Suite struct UserSettingsTests {
    private let defaults = UserDefaults(suiteName: "s-\(UUID())")!

    @Test func firstLaunchUsesDefaultsWithoutWritingThem() {
        let settings = UserSettings(defaults: defaults)
        #expect(settings.themeID == "mint-dark")
        #expect(settings.showDemoWorld)
        #expect(settings.hubAddress == HubDirectory.defaultAddress.description)
        #expect(["theme", "show-demo-world", "hub-address"].allSatisfy { defaults.object(forKey: $0) == nil })
    }

    @Test func readsValuesSavedByEarlierVersions() {
        defaults.set("sora-light", forKey: "theme")
        defaults.set(false, forKey: "show-demo-world")
        defaults.set("hub.example.com:4000", forKey: "hub-address")
        let settings = UserSettings(defaults: defaults)
        #expect(settings.themeID == "sora-light" && !settings.showDemoWorld && settings.hubAddress == "hub.example.com:4000")
    }

    @Test func changesAreSavedUnderTheSameKeys() {
        let settings = UserSettings(defaults: defaults)
        settings.themeID = "tale-dark"
        settings.showDemoWorld = false
        #expect(settings.setHubAddress("hub.example.com:4000"))
        #expect(defaults.string(forKey: "theme") == "tale-dark")
        #expect(defaults.object(forKey: "show-demo-world") as? Bool == false)
        #expect(defaults.string(forKey: "hub-address") == "hub.example.com:4000")
        let next = UserSettings(defaults: defaults)
        #expect(next.themeID == "tale-dark" && !next.showDemoWorld && next.hubAddress == "hub.example.com:4000")
    }

    /// 無くなったテーマが保存されていても、Picker の選択が空にならない。
    @Test func unknownThemeFallsBackToTheDefault() {
        defaults.set("gone", forKey: "theme")
        #expect(UserSettings(defaults: defaults).themeID == "mint-dark")
    }

    @Test func hubAddressIsCheckedAndEmptyResetsIt() {
        let settings = UserSettings(defaults: defaults)
        #expect(settings.setHubAddress("  hub.example.com "))
        #expect(settings.hubAddress == "hub.example.com:\(HubDirectory.defaultAddress.port)")
        #expect(!settings.setHubAddress("hub.example.com:99999"))
        #expect(settings.hubAddress == "hub.example.com:\(HubDirectory.defaultAddress.port)", "不正な値では変えない")
        #expect(settings.setHubAddress("  "))
        #expect(settings.hubAddress == HubDirectory.defaultAddress.description)
        #expect(defaults.object(forKey: "hub-address") == nil)
    }

    @Test func storeSharesTheSameSettings() {
        let store = CockpitStore(secrets: MemorySecretStore(), defaults: defaults)
        #expect(store.setHubAddress("hub.example.com:4000"))
        #expect(store.hubAddress == "hub.example.com:4000" && store.settings.hubAddress == store.hubAddress)
        #expect(!store.setHubAddress("a b"))
    }

    @Test func hidingTheDemoLeavesIt() {
        let store = CockpitStore(secrets: MemorySecretStore(), defaults: defaults)
        store.openDemo()
        store.setShowDemoWorld(true)
        #expect(store.isDemo)
        store.setShowDemoWorld(false)
        #expect(store.world == nil && !store.settings.showDemoWorld)
    }

    @Test func hidingTheDemoKeepsARealConnection() {
        let store = CockpitStore(secrets: MemorySecretStore(), defaults: defaults)
        store.begin(World(id: "w", name: "w", endpoints: [], credential: .creoID), ScriptedSession())
        store.setShowDemoWorld(false)
        #expect(store.world?.id == "w" && !store.settings.showDemoWorld)
        store.disconnect()
    }
}
