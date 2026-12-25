import SwiftUI

/// 設定の入口は一覧と会話の画面の 2 つ、画面はこの 1 つ。
struct SettingsView: View {
    @Environment(CockpitStore.self) private var store
    @Environment(\.dismiss) private var dismiss
    @State private var hub = ""
    @State private var hubInvalid = false
    @State private var deleting: CreoAccount?

    var body: some View {
        @Bindable var settings = store.settings
        NavigationStack {
            Form {
                Section {
                    Picker("テーマ", selection: $settings.themeID) { ForEach(ThemeOption.all) { Text($0.label).tag($0.id) } }
                    Toggle("Demo World を表示", isOn: Binding { settings.showDemoWorld } set: { store.setShowDemoWorld($0) })
                        .accessibilityIdentifier("toggle-demo-world")
                } header: {
                    Text("表示")
                } footer: {
                    Text("Mac やサインイン無しで試せる体験用の World を一覧に表示します。")
                }
                accounts
                Section("接続") {
                    LabeledContent("Chronista Hub") {
                        TextField(HubDirectory.defaultAddress.description, text: $hub)
                            .multilineTextAlignment(.trailing)
                            .keyboardType(.URL).textInputAutocapitalization(.never).autocorrectionDisabled()
                    }
                    if hubInvalid { Text("「住所:番号」の形で入力してください。").foregroundStyle(.red) }
                }
                Section("サポートと規約") {
                    Link("プライバシーポリシー", destination: URL(string: "https://vantage-point.app/privacy")!)
                    Link("サポート", destination: URL(string: "https://vantage-point.app/support")!)
                    LabeledContent("バージョン", value: Self.version)
                }
            }
            .navigationTitle("設定")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                Button("完了") {
                    hubInvalid = !store.setHubAddress(hub)
                    if !hubInvalid { dismiss() }
                }
            }
            .onAppear { hub = store.hubAddress }
            // 削除が済むと Creo ID の節ごと消えることがあるので、節の外に付ける。
            .sheet(item: $deleting) { DeleteAccountView(account: $0) }
        }
        // 開いているシートには、元の画面の明暗の変更が届かない。
        .preferredColorScheme(ThemeOption.find(settings.themeID).scheme)
    }

    private static var version: String {
        func value(_ key: String) -> String { Bundle.main.object(forInfoDictionaryKey: key) as? String ?? "?" }
        return "\(value("CFBundleShortVersionString")) (\(value("CFBundleVersion")))"
    }

    @ViewBuilder private var accounts: some View {
        if !store.savedAccounts.isEmpty {
            Section("Creo ID") {
                ForEach(store.savedAccounts) { account in
                    let isActive = account.id == store.activeAccountID
                    Button { Task { await store.switchAccount(account.id) } } label: {
                        HStack {
                            Text(account.label).foregroundStyle(Color.primary)
                            Spacer()
                            if isActive { Image(systemName: "checkmark").accessibilityHidden(true) }
                        }
                    }
                    .accessibilityAddTraits(isActive ? .isSelected : [])
                    .swipeActions(allowsFullSwipe: false) { signOutButton(account) }
                    .contextMenu { signOutButton(account) }
                }
                Button(store.isSigningIn ? "サインイン中…" : "別のアカウントを追加", systemImage: "plus") { store.signIn(chooseAccount: true) }
                if let account = store.activeAccount {
                    Button("アカウントを削除…", role: .destructive) { deleting = account }
                }
                if let error = store.worldsError { Text(error).font(.footnote).foregroundStyle(.red) }
            }
            .disabled(store.isSigningIn)
        }
    }

    private func signOutButton(_ account: CreoAccount) -> some View {
        Button("サインアウト", systemImage: "rectangle.portrait.and.arrow.right", role: .destructive) {
            Task { await store.signOutAccount(account.id) }
        }
    }
}
