import XCTest

@_silgen_name("lua_wall_run") func luaWallRun(_ path: UnsafePointer<CChar>, _ label: UnsafePointer<CChar>) -> Int32

final class WallTests: XCTestCase {
    func testWhole() throws {
        let folder = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask)[0].appendingPathComponent("wall")
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        let path = folder.appendingPathComponent("result.jsonl").path
        let code = luaWallRun(path, "ios")
        let text = (try? String(contentsOfFile: path, encoding: .utf8)) ?? ""
        for line in text.split(separator: "\n") { print("WALL \(line)") }
        XCTAssertEqual(code, 0)
    }
}
