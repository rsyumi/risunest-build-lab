import XCTest

@_silgen_name("lua_wall_run") func luaWallRun(_ path: UnsafePointer<CChar>, _ label: UnsafePointer<CChar>) -> Int32

final class WallTests: XCTestCase {
    func testWhole() throws {
        let path = FileManager.default.temporaryDirectory.appendingPathComponent("lua-wall.jsonl").path
        let code = luaWallRun(path, "ios")
        let text = (try? String(contentsOfFile: path, encoding: .utf8)) ?? ""
        for line in text.split(separator: "\n") { print("WALL \(line)") }
        let attachment = XCTAttachment(string: text)
        attachment.lifetime = .keepAlways
        add(attachment)
        XCTAssertEqual(code, 0)
    }
}
