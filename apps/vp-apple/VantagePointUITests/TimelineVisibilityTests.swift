import XCTest

/// 会話の中身が、入力欄より上の見える範囲に収まる。
/// iOS 27 で、画面より短い会話が下端の外へ押し出され、欄が空白になったことがある。
final class TimelineVisibilityTests: XCTestCase {
    @MainActor
    func testShortConversationsStayAboveTheComposer() throws {
        continueAfterFailure = false
        let app = XCUIApplication()
        app.launch()
        app.buttons["open-demo"].tap()
        let composer = app.descendants(matching: .any)["composer"].firstMatch
        XCTAssertTrue(composer.waitForExistence(timeout: 5))
        let lastReply = app.staticTexts.matching(NSPredicate(format: "label CONTAINS '最初の設計図を貼りました'")).firstMatch
        assertVisible(lastReply, in: app, above: composer, "Demo を開いた直後")
        assertVisible(app.buttons["activity-group"].firstMatch, in: app, above: composer, "Demo を開いた直後")
        snap(app, "1-opened")

        app.buttons.matching(NSPredicate(format: "label CONTAINS 'couch-cockpit' AND label CONTAINS '返事待ち'")).firstMatch.tap()
        let option = app.buttons.matching(NSPredicate(format: "label BEGINSWITH '設計図を先に'")).firstMatch
        let answer = app.buttons["回答する"]
        assertVisible(option, in: app, above: composer, "質問のある会話を開いた直後")
        option.tap()
        assertVisible(answer, in: app, above: composer, "選択肢を選んだ後")
        XCTAssertTrue(answer.isEnabled)
        snap(app, "2-selected")

        // テーマは端末に残るので、ほかのテストのために元へ戻す。戻した後も確かめる。
        for (from, to) in [("Mint Dark", "Mint Light"), ("Mint Light", "Mint Dark")] {
            app.buttons["open-settings"].tap()
            XCTAssertTrue(app.navigationBars["設定"].waitForExistence(timeout: 5))
            app.pickTheme(from: from, to: to)
            app.buttons["完了"].tap()
            XCTAssertTrue(app.navigationBars["設定"].waitForNonExistence(timeout: 5))
            assertVisible(option, in: app, above: composer, "\(to) に変えた後")
            assertVisible(answer, in: app, above: composer, "\(to) に変えた後")
            snap(app, "3-\(to)")
        }
    }

    /// 欄の上端から入力欄までの間に、全体が入っている。並べ直しが落ち着くまで少し待つ。
    @MainActor
    private func assertVisible(_ element: XCUIElement, in app: XCUIApplication, above composer: XCUIElement, _ when: String,
                               file: StaticString = #filePath, line: UInt = #line) {
        XCTAssertTrue(element.waitForExistence(timeout: 5), "\(when): 見つからない", file: file, line: line)
        let deadline = Date.now.addingTimeInterval(5)
        var frame = CGRect.zero, top: CGFloat = 0, bottom: CGFloat = 0
        repeat {
            let timeline = app.timeline.frame
            (frame, top, bottom) = (element.frame, timeline.minY, min(timeline.maxY, composer.frame.minY))
            if !frame.isEmpty, frame.minY >= top - 1, frame.maxY <= bottom + 1, element.isHittable { return }
            Thread.sleep(forTimeInterval: 0.25)
        } while Date.now < deadline
        XCTFail("\(when): \(frame.minY)〜\(frame.maxY) が、見える範囲 \(top)〜\(bottom) に収まっていない", file: file, line: line)
    }

    @MainActor
    private func snap(_ app: XCUIApplication, _ name: String) {
        let shot = XCTAttachment(screenshot: app.screenshot())
        shot.name = name
        shot.lifetime = .keepAlways
        add(shot)
    }
}
