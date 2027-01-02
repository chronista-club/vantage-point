import XCTest

/// 会話を行き来しても、読んでいた所に戻る。
final class ScrollMemoryTests: XCTestCase {
    @MainActor
    func testReadingPositionSurvivesSwitchingLanes() {
        continueAfterFailure = false
        let app = XCUIApplication()
        app.launch()
        app.buttons["open-demo"].tap()
        let composer = app.descendants(matching: .any)["composer"].firstMatch
        XCTAssertTrue(composer.waitForExistence(timeout: 5))

        // 「two」を上端へ寄せても末尾に着かない長さにする。iPad は画面が高いので、もう 2 回送る。
        let answer = app.buttons["回答する"]
        let isPad = UIDevice.current.userInterfaceIdiom == .pad
        for word in ["one", "two", "three"] + (isPad ? ["four", "five"] : []) {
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
        // 返事はどれも同じ文なので、1 つしか無い書き出しを目印にする。
        let mark = app.timeline.staticTexts.matching(NSPredicate(format: "label CONTAINS '「two」'")).firstMatch
        bringNearTop(mark, in: app)
        XCTAssertTrue(pill.exists)
        let reading = mark.frame.minY
        snap(app, "1-reading")

        lane(app, "vantage-point couch-cockpit").tap()
        XCTAssertTrue(app.staticTexts.matching(NSPredicate(format: "label CONTAINS '骨組みと会話の流れ'")).firstMatch.waitForExistence(timeout: 5))
        XCTAssertFalse(pill.exists, "初めて開く会話は最新から")
        lane(app, "vantage-point lead").tap()
        XCTAssertTrue(pill.waitForExistence(timeout: 5))
        Thread.sleep(forTimeInterval: 1)
        snap(app, "2-back")
        XCTAssertTrue(mark.isHittable, "読んでいた行が見えない")
        let back = mark.frame.minY
        XCTAssertEqual(back, reading, accuracy: 30)

        // 触らずにもう一度往復しても、覚えた位置は変わらない。
        lane(app, "vantage-point couch-cockpit").tap()
        lane(app, "vantage-point lead").tap()
        XCTAssertTrue(pill.waitForExistence(timeout: 5))
        Thread.sleep(forTimeInterval: 1)
        XCTAssertEqual(mark.frame.minY, back, accuracy: 5)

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

    /// 目印を、会話の欄の上端のすぐ下へ動かす。欄の位置もスワイプで動く量も機種ごとに違うので、見ながら合わせる。
    /// この範囲なら、前の質問カードは欄の外にあり、一番上は目印と同じやりとりの行になる。
    @MainActor
    private func bringNearTop(_ mark: XCUIElement, in app: XCUIApplication) {
        let timeline = app.timeline
        for _ in 0..<8 {
            let y = mark.exists ? mark.frame.minY - timeline.frame.minY : .infinity
            if (30...110).contains(y) { return }
            let start = timeline.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5))
            // 大きく動かすと惰性が付くので、少しずつ、止めてから離す。
            let dy = min(max(70 - y, -200), 200)
            start.press(forDuration: 0.05, thenDragTo: start.withOffset(CGVector(dx: 0, dy: dy)), withVelocity: .slow, thenHoldForDuration: 0.3)
            Thread.sleep(forTimeInterval: 0.5)
        }
        XCTFail("目印を上端の近くへ動かせない: \(mark.exists ? mark.frame.debugDescription : "見つからない")、欄 \(timeline.frame)")
    }

    @MainActor
    private func snap(_ app: XCUIApplication, _ name: String) {
        let shot = XCTAttachment(screenshot: app.screenshot())
        shot.name = name
        shot.lifetime = .keepAlways
        add(shot)
    }
}
