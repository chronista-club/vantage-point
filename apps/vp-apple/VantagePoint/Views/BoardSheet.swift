import CreoUI
import SwiftUI

struct BoardSheet: View {
    @Environment(CockpitStore.self) private var store
    @Environment(\.dismiss) private var dismiss
    @Environment(\.creoTheme) private var theme
    @State private var selectedID: String?

    private var item: BoardItem? { store.boardItems.first { $0.id == selectedID } ?? store.boardItems.first }

    var body: some View {
        NavigationStack {
            VStack(spacing: 0) {
                if store.boardItems.count > 1 { chips }
                if let item { BoardItemView(item: item).id(item) } else {
                    ContentUnavailableView("Board は空です", systemImage: "list.clipboard", description: Text("設計図やレポートが貼られると、ここに並びます。"))
                }
            }
            .background(theme.surfaceBgBase)
            .foregroundStyle(theme.textPrimary)
            .navigationTitle(item?.displayTitle ?? "Board")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar { Button("閉じる") { dismiss() } }
        }
        .presentationDetents([.medium, .large])
        .task { await store.refreshBoard() }
    }

    private var chips: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack {
                ForEach(store.boardItems) { entry in
                    let isOn = entry.id == item?.id
                    Button { selectedID = entry.id } label: {
                        Text(entry.displayTitle).creoText(.bodyHelper).lineLimit(1).padding(.horizontal, 12).frame(maxWidth: 200, minHeight: 44)
                            .foregroundStyle(isOn ? theme.brandPrimary : theme.textSecondary)
                            .background(isOn ? theme.brandPrimarySubtle : theme.surfaceSurface, in: .capsule)
                    }.buttonStyle(.plain).accessibilityAddTraits(isOn ? .isSelected : [])
                }
            }.padding(CreoUITokens.spacingS)
        }
    }
}

extension BoardItem: Hashable {
    func hash(into hasher: inout Hasher) { hasher.combine(id) }
}

private struct BoardItemView: View {
    let item: BoardItem

    var body: some View {
        switch item.kind {
        case .html: BlueprintView(html: item.content)
        case .markdown: page { MarkdownView(text: item.content) }
        case .text: page { CodeText(text: item.content) }
        case .image:
            if let image = DataURL.decode(item.content).flatMap(UIImage.init(data:)) {
                page { Image(uiImage: image).resizable().scaledToFit().accessibilityLabel(item.displayTitle) }
            } else {
                ContentUnavailableView("画像は Mac にあります", systemImage: "photo", description: Text("縮小版が届いていないため、ここでは表示できません。"))
            }
        case .browser:
            if let url = URL(string: item.content), ["http", "https"].contains(url.scheme) {
                ContentUnavailableView { Label("Web ページ", systemImage: "safari") } description: { Text(item.content) } actions: { Link("Safari で開く", destination: url) }
            } else { unsupported }
        case .drawio, .other: unsupported
        }
    }

    private var unsupported: some View {
        ContentUnavailableView("この種類は Mac で開いてください", systemImage: "macbook")
    }

    private func page(@ViewBuilder _ content: () -> some View) -> some View {
        ScrollView { content().padding(CreoUITokens.spacingM).frame(maxWidth: CreoUITokens.layoutContainerM).frame(maxWidth: .infinity) }
    }
}
