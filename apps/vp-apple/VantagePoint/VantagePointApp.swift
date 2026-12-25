import CreoUI
import SwiftUI

@main
struct VantagePointApp: App {
    @State private var store = CockpitStore()
    @Environment(\.scenePhase) private var scenePhase

    private var option: ThemeOption { .find(store.settings.themeID) }

    var body: some Scene {
        WindowGroup {
            RootView()
                .environment(store)
                .creoTheme(option.theme)
                .tint(option.theme.brandPrimary)
                .preferredColorScheme(option.scheme)
                .task { await store.bootstrap() }
                .onOpenURL { store.open(url: $0) }
                .onChange(of: scenePhase) { _, phase in if phase == .active { store.resume() } }
        }
    }
}
