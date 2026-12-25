import XCTest

/// 設定は World につないだまま開け、Demo World を隠すと一覧へ戻る。
final class SettingsTests: XCTestCase {
    @MainActor
    func testSettingsFromCockpitAndHidingTheDemo() throws {
        continueAfterFailure = false
        let app = XCUIApplication()
        app.launch()
        app.buttons["open-demo"].tap()
        let composer = app.descendants(matching: .any)["composer"].firstMatch
        XCTAssertTrue(composer.waitForExistence(timeout: 5))

        let gear = app.buttons["open-settings"]
        XCTAssertGreaterThanOrEqual(gear.frame.width, 44)
        XCTAssertGreaterThanOrEqual(gear.frame.height, 44)
        gear.tap()
        let toggle = app.switches["toggle-demo-world"]
        XCTAssertTrue(toggle.waitForExistence(timeout: 5))
        XCTAssertEqual(toggle.value as? String, "1")
        snap(app, "1-settings-dark")

        // テーマは、設定を開いたまま全体に効く。
        pickTheme(app, from: "Mint Dark", to: "Mint Light")
        snap(app, "2-settings-light")
        app.buttons["完了"].tap()
        XCTAssertTrue(composer.waitForExistence(timeout: 5), "設定を閉じても World につないだまま")
        snap(app, "3-cockpit-light")
        gear.tap()
        XCTAssertTrue(toggle.waitForExistence(timeout: 5))
        pickTheme(app, from: "Mint Light", to: "Mint Dark")

        flip(toggle, to: "0")
        XCTAssertTrue(app.navigationBars["設定"].exists, "World を離れても、設定は開いたまま")
        app.buttons["完了"].tap()
        XCTAssertTrue(app.navigationBars["あなたの Machines"].waitForExistence(timeout: 5))
        XCTAssertFalse(app.buttons["open-demo"].exists)
        snap(app, "4-worlds-without-demo")

        // 設定は端末に残るので、ほかのテストのために戻す。
        app.buttons["open-settings"].tap()
        XCTAssertTrue(toggle.waitForExistence(timeout: 5))
        flip(toggle, to: "1")
        app.buttons["完了"].tap()
        XCTAssertTrue(app.buttons["open-demo"].waitForExistence(timeout: 5))
    }

    /// 設定を開いている間に届いたペアリングの確認は、設定を閉じさせず、閉じた後に出す。
    @MainActor
    func testPairingLinkWaitsForSettingsToClose() throws {
        continueAfterFailure = false
        let app = XCUIApplication()
        app.launch()
        app.buttons["open-demo"].tap()
        let gear = app.buttons["open-settings"], settings = app.navigationBars["設定"]
        XCTAssertTrue(gear.waitForExistence(timeout: 5))
        let closers: [() -> Void] = [
            { app.buttons["完了"].tap() },
            { settings.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5))
                .press(forDuration: 0.1, thenDragTo: app.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.95))) },
        ]
        for close in closers {
            wait(for: [expectation(for: NSPredicate(format: "isHittable == true"), evaluatedWith: gear)], timeout: 5)
            gear.tap()
            XCTAssertTrue(settings.waitForExistence(timeout: 5))
            // `app.open` はアプリを起動し直すので、動いているまま受け取る経路にならない。
            let hex = String(repeating: "ab", count: 32)
            XCUIDevice.shared.system.open(try XCTUnwrap(URL(string: "vp://pair?host=192.168.1.5:32001&cert_sha256=\(hex)&token=pair:x&name=mac")))
            let allow = XCUIApplication(bundleIdentifier: "com.apple.springboard").buttons
                .matching(NSPredicate(format: "label IN {'Open', '開く'}")).firstMatch
            if allow.waitForExistence(timeout: 3) { allow.tap() }
            let title = app.staticTexts["この Mac とペアリングしますか？"]
            XCTAssertFalse(title.waitForExistence(timeout: 2))
            XCTAssertTrue(settings.exists, "アカウントの削除の途中かもしれないので、設定は閉じない")
            close()
            XCTAssertTrue(title.waitForExistence(timeout: 5))
            app.buttons["やめる"].tap()
            XCTAssertTrue(title.waitForNonExistence(timeout: 5))
            XCTAssertFalse(settings.exists)
        }
    }

    @MainActor
    private func flip(_ toggle: XCUIElement, to value: String) {
        // 行の中央は文字なので、右端のつまみを押す。
        toggle.coordinate(withNormalizedOffset: CGVector(dx: 0.93, dy: 0.5)).tap()
        wait(for: [expectation(for: NSPredicate(format: "value == %@", value), evaluatedWith: toggle)], timeout: 5)
    }

    @MainActor
    private func pickTheme(_ app: XCUIApplication, from: String, to: String) {
        app.buttons.matching(NSPredicate(format: "label CONTAINS %@", from)).firstMatch.tap()
        let option = app.buttons[to].firstMatch
        XCTAssertTrue(option.waitForExistence(timeout: 5))
        option.tap()
        XCTAssertTrue(app.buttons.matching(NSPredicate(format: "label CONTAINS %@", to)).firstMatch.waitForExistence(timeout: 5))
        Thread.sleep(forTimeInterval: 1)
    }

    @MainActor
    private func snap(_ app: XCUIApplication, _ name: String) {
        let shot = XCTAttachment(screenshot: app.screenshot())
        shot.name = name
        shot.lifetime = .keepAlways
        add(shot)
    }
}
