import XCTest

extension XCUIApplication {
    /// 会話の欄。画面には横に流れる lane の並びもあるので、一番背の高いものを選ぶ。
    @MainActor
    var timeline: XCUIElement {
        let all = scrollViews.allElementsBoundByIndex
        return all.max { $0.frame.height < $1.frame.height } ?? scrollViews.firstMatch
    }

    /// 開いている設定で、テーマを選び直す。
    @MainActor
    func pickTheme(from: String, to: String) {
        buttons.matching(NSPredicate(format: "label CONTAINS %@", from)).firstMatch.tap()
        let option = buttons[to].firstMatch
        XCTAssertTrue(option.waitForExistence(timeout: 5))
        option.tap()
        XCTAssertTrue(buttons.matching(NSPredicate(format: "label CONTAINS %@", to)).firstMatch.waitForExistence(timeout: 5))
        Thread.sleep(forTimeInterval: 1)
    }
}
