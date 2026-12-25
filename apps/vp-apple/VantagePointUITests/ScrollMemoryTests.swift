import XCTest

/// 会話を行き来しても、読んでいた所に戻る。
final class ScrollMemoryTests: XCTestCase {
    @MainActor
    func testReadingPositionSurvivesSwitchingLanes() throws {
        continueAfterFailure = false
        let app = XCUIApplication()
        app.launch()
        app.buttons["open-demo"].tap()
        let composer = app.descendants(matching: .any)["composer"].firstMatch
        XCTAssertTrue(composer.waitForExistence(timeout: 5))

        // 画面に収まらない長さにする。
        let answer = app.buttons["回答する"]
        for word in ["one", "two", "three"] {
            composer.tap()
            composer.typeText(word)
            app.buttons["送信"].tap()
            wait(for: [expectation(for: NSPredicate(format: "isHittable == true"), evaluatedWith: answer)], timeout: 15)
        }
        let pill = app.buttons["jump-latest"]
        XCTAssertFalse(pill.exists)

        app.swipeDown()
        app.swipeDown()
        XCTAssertTrue(pill.waitForExistence(timeout: 5))
        pill.tap()
        wait(for: [expectation(for: NSPredicate(format: "isHittable == true"), evaluatedWith: answer)], timeout: 5)
        XCTAssertFalse(pill.exists)

        // 終わった質問カードより下を読む。カードは履歴に無いので、戻った時にその分だけ上が詰まる。
        app.swipeDown()
        XCTAssertTrue(pill.waitForExistence(timeout: 5))
        Thread.sleep(forTimeInterval: 1.5)
        let texts = visibleTexts(app)
        XCTAssertFalse(texts.isEmpty)
        snap(app, "1-reading")

        lane(app, "vantage-point couch-cockpit").tap()
        XCTAssertTrue(app.staticTexts.matching(NSPredicate(format: "label CONTAINS '骨組みと会話の流れ'")).firstMatch.waitForExistence(timeout: 5))
        XCTAssertFalse(pill.exists, "初めて開く会話は最新から")
        lane(app, "vantage-point lead").tap()
        XCTAssertTrue(pill.waitForExistence(timeout: 5))
        Thread.sleep(forTimeInterval: 1)
        snap(app, "2-back")
        let top = try XCTUnwrap(texts.min { $0.value < $1.value }), back = visibleTexts(app)
        XCTAssertEqual(try XCTUnwrap(back[top.key], "読んでいた「\(top.key)」が見えない"), top.value, accuracy: 30)

        // 触らずにもう一度往復しても、覚えた位置は変わらない。
        lane(app, "vantage-point couch-cockpit").tap()
        lane(app, "vantage-point lead").tap()
        XCTAssertTrue(pill.waitForExistence(timeout: 5))
        Thread.sleep(forTimeInterval: 1)
        XCTAssertEqual(try XCTUnwrap(visibleTexts(app)[top.key]), try XCTUnwrap(back[top.key]), accuracy: 5)

        pill.tap()
        wait(for: [expectation(for: NSPredicate(format: "isHittable == true"), evaluatedWith: answer)], timeout: 5)
        XCTAssertFalse(pill.exists)
        lane(app, "vantage-point couch-cockpit").tap()
        lane(app, "vantage-point lead").tap()
        wait(for: [expectation(for: NSPredicate(format: "isHittable == true"), evaluatedWith: answer)], timeout: 5)
        XCTAssertFalse(pill.exists, "最新に付いていた会話は、最新へ戻る")
        snap(app, "3-latest")
    }

    @MainActor
    func testUnpinnedLaneCanBePlacedFromTheLaneMenu() throws {
        continueAfterFailure = false
        let app = XCUIApplication()
        app.launch()
        app.buttons["open-demo"].tap()
        XCTAssertTrue(lane(app, "vantage-point lead").waitForExistence(timeout: 5))
        app.buttons["lane-menu"].tap()
        app.buttons["#1–#8 に置く"].tap()
        app.buttons.matching(NSPredicate(format: "label BEGINSWITH '#2 '")).firstMatch.tap()
        let moved = app.buttons.matching(NSPredicate(format: "label BEGINSWITH '2 番、vantage-point lead'")).firstMatch
        XCTAssertTrue(moved.waitForExistence(timeout: 5))
        XCTAssertTrue(app.buttons.matching(NSPredicate(format: "label BEGINSWITH '1 番、vantage-point couch-cockpit'")).firstMatch.exists, "居た lane と入れ替わる")
    }

    @MainActor
    private func lane(_ app: XCUIApplication, _ name: String) -> XCUIElement {
        app.buttons.matching(NSPredicate(format: "label CONTAINS %@", "番、\(name)")).firstMatch
    }

    /// 会話の欄で見えている文と、その高さ。
    @MainActor
    private func visibleTexts(_ app: XCUIApplication) -> [String: CGFloat] {
        let all = app.scrollViews.staticTexts.allElementsBoundByIndex.filter { $0.exists && $0.isHittable && $0.frame.minY > 250 }
        return Dictionary(all.map { ($0.label, $0.frame.minY) }, uniquingKeysWith: { first, _ in first })
    }

    @MainActor
    private func snap(_ app: XCUIApplication, _ name: String) {
        let shot = XCTAttachment(screenshot: app.screenshot())
        shot.name = name
        shot.lifetime = .keepAlways
        add(shot)
    }
}
