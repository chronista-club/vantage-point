import CreoUI
import SwiftUI

@main
struct VantagePointApp: App {
    @State private var store = CockpitStore()
    @AppStorage("theme") private var themeID = "mint-dark"
    @Environment(\.scenePhase) private var scenePhase

    var body: some Scene {
        WindowGroup {
            RootView()
                .environment(store)
                .creoTheme(ThemeOption.find(themeID).theme)
                .tint(ThemeOption.find(themeID).theme.brandPrimary)
                .preferredColorScheme(ThemeOption.find(themeID).scheme)
                .task { await store.bootstrap() }
                .onOpenURL { store.open(url: $0) }
                .onChange(of: scenePhase) { _, phase in if phase == .active { store.resume() } }
        }
    }
}
