import CreoUI
import SwiftUI

struct WorldsView: View {
    @Environment(CockpitStore.self) private var store
    @Environment(\.creoTheme) private var theme
    @State private var manualAddress = ""
    @State private var manualInvalid = false
    @State private var showsManual = false
    @State private var showsSettings = false

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: CreoUITokens.spacingM) {
                if let error = store.worldsError {
                    Label(error, systemImage: "exclamationmark.triangle").creoText(.bodyHelper).foregroundStyle(theme.semanticError)
                }
                account
                ForEach(store.hubWorlds) { row($0, saved: false) }
                ForEach(store.savedWorlds) { row($0, saved: true) }
                demo
                manual
            }
            .padding(CreoUITokens.spacingM)
            .frame(maxWidth: CreoUITokens.layoutContainerS)
            .frame(maxWidth: .infinity)
        }
        .background(theme.surfaceBgBase)
        .foregroundStyle(theme.textPrimary)
        .navigationTitle("あなたの Worlds")
        .toolbar {
            Button("設定", systemImage: "gearshape") { showsSettings = true }
        }
        .refreshable { if store.isSignedIn { await store.reload() } }
        .sheet(isPresented: $showsSettings) { SettingsView() }
    }

    @ViewBuilder private var account: some View {
        if store.isSignedIn {
            if let email = store.activeAccountEmail {
                Text(email).creoText(.bodyCaption).foregroundStyle(theme.textTertiary).accessibilityLabel("サインイン中の Creo ID: \(email)")
            }
            HStack {
                Text(store.isDiscovering ? "探しています…" : store.hubWorlds.isEmpty ? "見つかった World はありません。" : "Creo ID で見つけた World")
                    .creoText(.bodyHelper).foregroundStyle(theme.textSecondary)
                Spacer()
                if store.isDiscovering { ProgressView() } else {
                    Button("再読み込み", systemImage: "arrow.clockwise") { Task { await store.reload() } }
                        .labelStyle(.iconOnly).frame(minWidth: 44, minHeight: 44)
                }
            }
        } else {
            CreoCard {
                VStack(alignment: .leading, spacing: CreoUITokens.spacingS) {
                    Text("Creo ID でつなぐ").creoText(.titleCard)
                    Text("Mac の Vantage Point と同じ Creo ID でサインインすると、動いている World が自動で並びます。")
                        .creoText(.bodyHelper).foregroundStyle(theme.textSecondary)
                    CreoButton(store.isSigningIn ? "サインイン中…" : "Creo ID でサインイン") { store.signIn() }
                        .disabled(store.isSigningIn)
                    Button("別のアカウントを選んでサインイン") { store.signIn(chooseAccount: true) }
                        .buttonStyle(.plain).creoText(.bodyHelper).foregroundStyle(theme.textSecondary)
                        .frame(minHeight: 44).disabled(store.isSigningIn)
                }.frame(maxWidth: .infinity, alignment: .leading)
            }
        }
    }

    private func row(_ world: World, saved: Bool) -> some View {
        Button { store.connect(world) } label: {
            CreoCard {
                HStack(spacing: CreoUITokens.spacingS) {
                    Circle().fill(saved ? theme.textTertiary : world.isOnline ? theme.semanticSuccess : theme.surfaceBorder).frame(width: 10, height: 10)
                    VStack(alignment: .leading, spacing: 2) {
                        Text(world.name).creoText(.bodyEmphasis)
                        Text(saved ? world.endpoints.first?.description ?? "" : world.isOnline ? "オンライン" : "オフライン")
                            .creoText(.bodyCaption).foregroundStyle(theme.textSecondary)
                    }
                    Spacer()
                    Image(systemName: "chevron.right").foregroundStyle(theme.textTertiary)
                }
            }
        }
        .buttonStyle(.plain)
        .contextMenu {
            Button("登録した証明書を忘れる", systemImage: "lock.rotation") { store.forgetPin(world) }
            if saved { Button("一覧から消す", systemImage: "trash", role: .destructive) { store.forget(world) } }
        }
    }

    private var demo: some View {
        Button { store.openDemo() } label: {
            CreoCard(variant: .outlined) {
                HStack {
                    VStack(alignment: .leading, spacing: 2) {
                        Text("✨ Demo World を試す").creoText(.bodyEmphasis)
                        Text("Mac もサインインも不要。端末の中だけで動きます。").creoText(.bodyCaption).foregroundStyle(theme.textSecondary)
                    }
                    Spacer()
                    Image(systemName: "chevron.right").foregroundStyle(theme.textTertiary)
                }
            }
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier("open-demo")
    }

    private var manual: some View {
        DisclosureGroup("IP で手動追加（予備）", isExpanded: $showsManual) {
            VStack(alignment: .leading, spacing: CreoUITokens.spacingS) {
                TextField("192.168.1.10:32001", text: $manualAddress)
                    .textFieldStyle(.roundedBorder).keyboardType(.URL).textInputAutocapitalization(.never).autocorrectionDisabled()
                    .onSubmit(add)
                if manualInvalid { Text("「住所:番号」の形で入力してください。").creoText(.bodyCaption).foregroundStyle(theme.semanticError) }
                CreoButton("つなぐ", variant: .secondary, action: add)
            }.padding(.top, CreoUITokens.spacingS)
        }
        .creoText(.bodyHelper).foregroundStyle(theme.textSecondary)
    }

    private func add() { manualInvalid = !store.addManual(address: manualAddress) }
}

private struct SettingsView: View {
    @Environment(CockpitStore.self) private var store
    @Environment(\.dismiss) private var dismiss
    @AppStorage("theme") private var themeID = "mint-dark"
    @State private var hub = ""
    @State private var hubInvalid = false
    @State private var deleting: CreoAccount?

    var body: some View {
        NavigationStack {
            Form {
                Picker("テーマ", selection: $themeID) { ForEach(ThemeOption.all) { Text($0.label).tag($0.id) } }
                Section("Chronista Hub") {
                    TextField(HubDirectory.defaultAddress.description, text: $hub)
                        .keyboardType(.URL).textInputAutocapitalization(.never).autocorrectionDisabled()
                    if hubInvalid { Text("「住所:番号」の形で入力してください。").foregroundStyle(.red) }
                }
                accounts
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
