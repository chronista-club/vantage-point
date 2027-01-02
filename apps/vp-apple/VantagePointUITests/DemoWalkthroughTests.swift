import XCTest

/// 審査員と同じ道筋。サインインも Mac も無しで、全画面に触れる。
final class DemoWalkthroughTests: XCTestCase {
    @MainActor
    func testReviewerWalkthrough() throws {
        continueAfterFailure = false
        let app = XCUIApplication()
        app.launch()
        snap(app, "1-worlds")
        app.buttons["open-demo"].tap()

        let composer = app.descendants(matching: .any)["composer"].firstMatch
        XCTAssertTrue(composer.waitForExistence(timeout: 5))
        // 続いた思考と tool は 1 行にたたまれ、押すと 1 件ずつ見える。
        let group = app.buttons["activity-group"].firstMatch
        XCTAssertTrue(group.waitForExistence(timeout: 5))
        XCTAssertFalse(app.buttons["思考"].exists)
        snap(app, "2-chat")
        group.tap()
        XCTAssertTrue(app.buttons["思考"].waitForExistence(timeout: 5))
        snap(app, "2b-activity-open")

        app.buttons.matching(NSPredicate(format: "label CONTAINS 'couch-cockpit' AND label CONTAINS '返事待ち'")).firstMatch.tap()
        let option = app.buttons.matching(NSPredicate(format: "label BEGINSWITH '設計図を先に'")).firstMatch
        XCTAssertTrue(option.waitForExistence(timeout: 5))
        option.tap()
        snap(app, "3-question")
        app.buttons["回答する"].tap()
        XCTAssertTrue(app.staticTexts.matching(NSPredicate(format: "label CONTAINS 'Board の設計図と決定メモを見ながら進めましょう'")).firstMatch.waitForExistence(timeout: 10))

        // 音声・送信は別々のボタンで、どちらも押せる大きさがある。
        let mic = app.buttons["voice-toggle"]
        XCTAssertTrue(mic.isHittable)
        XCTAssertGreaterThanOrEqual(mic.frame.width, 44)

        composer.tap()
        composer.typeText("hello")
        app.buttons["送信"].tap()
        // 応答の終わりまで画面が付いていき、次の選択がそのまま押せる。
        let reachable = expectation(for: NSPredicate(format: "isHittable == true"), evaluatedWith: app.buttons["回答する"])
        wait(for: [reachable], timeout: 15)
        snap(app, "4-after-send")

        app.buttons["open-board"].tap()
        XCTAssertTrue(app.webViews.firstMatch.waitForExistence(timeout: 10))
        XCTAssertTrue(app.webViews.staticTexts["片手で回す操作画面"].waitForExistence(timeout: 10))
        snap(app, "5-board-html")
        app.buttons["決定メモ"].tap()
        XCTAssertTrue(app.staticTexts["今日の決定"].waitForExistence(timeout: 5))
        snap(app, "6-board-markdown")
        app.buttons["色の見本"].tap()
        XCTAssertTrue(app.images["色の見本"].waitForExistence(timeout: 5))
        app.buttons["閉じる"].firstMatch.tap()

        app.buttons["ほかの repo と lane を選ぶ"].tap()
        XCTAssertTrue(app.staticTexts["止まっている repo"].waitForExistence(timeout: 5) || app.navigationBars["Repo と lane"].exists)
        snap(app, "7-picker")
    }

    @MainActor
    private func snap(_ app: XCUIApplication, _ name: String) {
        let shot = XCTAttachment(screenshot: app.screenshot())
        shot.name = name
        shot.lifetime = .keepAlways
        add(shot)
    }
}
