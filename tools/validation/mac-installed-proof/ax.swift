import AppKit
import ApplicationServices
import CryptoKit
import Foundation

struct Refusal: Error, CustomStringConvertible { let description: String }

func fail(_ description: String) throws -> Never { throw Refusal(description: description) }

func attribute(_ element: AXUIElement, _ name: String) -> AnyObject? {
    var result: CFTypeRef?
    return AXUIElementCopyAttributeValue(element, name as CFString, &result) == .success ? result : nil
}

func elements(_ element: AXUIElement, _ name: String) -> [AXUIElement] {
    attribute(element, name) as? [AXUIElement] ?? []
}

func sha(_ value: String) -> String {
    SHA256.hash(data: Data(value.utf8)).map { String(format: "%02x", $0) }.joined()
}

struct Entry {
    let element: AXUIElement
    let role: String
    let labels: [String]
    let path: [Int]
    let frame: CGRect?
    let raw: String?

    init(_ element: AXUIElement, _ path: [Int]) {
        self.element = element
        self.path = path
        role = attribute(element, kAXRoleAttribute) as? String ?? ""
        raw = attribute(element, kAXValueAttribute) as? String
        let labels = [attribute(element, kAXTitleAttribute) as? String,
                      attribute(element, kAXDescriptionAttribute) as? String,
                      role == kAXStaticTextRole ? raw : nil]
        self.labels = labels.compactMap { $0 }.filter { !$0.isEmpty }
        var point = CGPoint.zero
        var size = CGSize.zero
        if let position = attribute(element, kAXPositionAttribute), let dimensions = attribute(element, kAXSizeAttribute),
           CFGetTypeID(position) == AXValueGetTypeID(), CFGetTypeID(dimensions) == AXValueGetTypeID(),
           AXValueGetValue(position as! AXValue, .cgPoint, &point),
           AXValueGetValue(dimensions as! AXValue, .cgSize, &size) {
            frame = CGRect(origin: point, size: size)
        } else {
            frame = nil
        }
    }

    func report(privateLabels: Bool) -> [String: Any] {
        var row: [String: Any] = ["role": role, "path": path, "enabled": (attribute(element, kAXEnabledAttribute) as? NSNumber)?.boolValue ?? true]
        if privateLabels { row["labels"] = labels.map { String($0.prefix(160)) } }
        row["labelSha256s"] = labels.map(sha)
        row["valueSha256"] = raw.map(sha)
        row["valueBytes"] = raw?.utf8.count
        if role == kAXCheckBoxRole { row["checked"] = (attribute(element, kAXValueAttribute) as? NSNumber)?.intValue }
        return row
    }
}

func walk(_ app: AXUIElement) -> [Entry] {
    var seen = Set<AXUIElement>()
    var rows = [Entry]()
    var next = elements(app, kAXWindowsAttribute).enumerated().reversed().map { ($0.element, [$0.offset]) }
    while let (element, path) = next.popLast() {
        guard rows.count < 3500, path.count < 22, seen.insert(element).inserted else { continue }
        rows.append(Entry(element, path))
        next.append(contentsOf: elements(element, kAXChildrenAttribute).enumerated().reversed().map { ($0.element, path + [$0.offset]) })
    }
    return rows
}

func write(_ value: Any) throws {
    let bytes = try JSONSerialization.data(withJSONObject: value, options: [.sortedKeys])
    try FileHandle.standardOutput.write(contentsOf: bytes + Data([10]))
}

func wait<T>(_ seconds: Double, _ body: () -> T?) throws -> T {
    let start = DispatchTime.now().uptimeNanoseconds
    repeat {
        if let value = body() { return value }
        Thread.sleep(forTimeInterval: 0.10)
    } while Double(DispatchTime.now().uptimeNanoseconds - start) < seconds * 1_000_000_000
    throw Refusal(description: "AX target not visible or ambiguous; inspect the private tree or navigate to the exact control")
}

func select(_ rows: [Entry], _ role: String, _ label: String, _ anchor: String?) -> Entry? {
    let matching = rows.filter { (role == "*" || $0.role == role) && $0.labels.contains(label) }
    guard let anchor else { return matching.count == 1 ? matching[0] : nil }
    let anchors = rows.filter { $0.labels.contains(anchor) }
    guard anchors.count == 1, let anchorFrame = anchors[0].frame else { return nil }
    let followingRows = rows.filter { row in
        row.path.first == anchors[0].path.first && row.frame.map { $0.minY > anchorFrame.minY } == true &&
        row.labels.contains { $0.hasSuffix(" Q4") || $0.hasSuffix(" Q8") || $0.hasSuffix(" BF16") }
    }
    let bottom = followingRows.compactMap { $0.frame?.minY }.min() ?? anchorFrame.minY + 370
    let scoped = matching.filter { row in
        row.path.first == anchors[0].path.first && row.frame.map {
            $0.minY >= anchorFrame.minY && $0.minY < bottom && $0.minY - anchorFrame.minY < 370
        } == true
    }
    return scoped.count == 1 ? scoped[0] : nil
}

func keyboard(_ pid: pid_t, _ key: CGKeyCode, flags: CGEventFlags = [], text: [UniChar] = []) throws {
    for isDown in [true, false] {
        guard let event = CGEvent(keyboardEventSource: nil, virtualKey: key, keyDown: isDown) else {
            try fail("could not construct keyboard event")
        }
        event.flags = flags
        if !text.isEmpty { event.keyboardSetUnicodeString(stringLength: text.count, unicodeString: text) }
        event.postToPid(pid)
    }
}

func main() throws {
    let args = Array(CommandLine.arguments.dropFirst())
    if args == ["trust"] {
        try write(["trusted": AXIsProcessTrusted(), "uid": getuid(), "consoleUid": (try? FileManager.default.attributesOfItem(atPath: "/dev/console")[.ownerAccountID]) ?? -1])
        return
    }
    guard args.count >= 2, AXIsProcessTrusted(), let pid = Int32(args[1]), pid > 1 else {
        try fail("AX grant or selected PID unavailable")
    }
    let _: NSRunningApplication = try wait(10) {
        guard let running = NSRunningApplication(processIdentifier: pid), !running.isTerminated else { return nil }
        return running
    }
    let app = AXUIElementCreateApplication(pid)
    AXUIElementSetMessagingTimeout(app, 0.20)
    if args[0] == "tree" {
        let rows = try wait(10) { let rows = walk(app); return rows.isEmpty ? nil : rows }
        try write(rows.map { $0.report(privateLabels: args.suffix(1) == ["private"]) })
        return
    }
    if args[0] == "close" {
        let window = try wait(8) { elements(app, kAXWindowsAttribute).first }
        guard let button = attribute(window, kAXCloseButtonAttribute), CFGetTypeID(button) == AXUIElementGetTypeID(),
              AXUIElementPerformAction(button as! AXUIElement, kAXPressAction as CFString) == .success else {
            try fail("could not close selected application by its native window")
        }
        try write(["closedWindow": true])
        return
    }
    guard args.count >= 4 else { try fail("use watch, press, input, or ensure followed by PID, AX role, and exact label") }
    let operation = args[0], role = args[2], label = args[3]
    let extra = args.count > 4 ? args[4] : nil
    let entry = try wait(12) { select(walk(app), role, label, operation == "press" ? extra : nil) }
    switch operation {
    case "watch": break
    case "press":
        guard AXUIElementPerformAction(entry.element, kAXPressAction as CFString) == .success else { try fail("AXPress refused the exact control") }
    case "ensure":
        guard let wanted = extra.flatMap(Int.init), [0, 1].contains(wanted),
              let current = (attribute(entry.element, kAXValueAttribute) as? NSNumber)?.intValue else { try fail("checkbox state unavailable") }
        if current != wanted {
            guard AXUIElementPerformAction(entry.element, kAXPressAction as CFString) == .success else { try fail("could not toggle checkbox") }
            let _: Entry = try wait(5) {
                guard let current = select(walk(app), role, label, nil),
                      (attribute(current.element, kAXValueAttribute) as? NSNumber)?.intValue == wanted else { return nil }
                return current
            }
        }
    case "input":
        guard let file = extra else { try fail("input requires UTF-8 text file") }
        let content = try String(contentsOfFile: file, encoding: .utf8)
        guard content.utf8.count <= 131072 else { try fail("input exceeds supported UI bound") }
        let assigned = AXUIElementSetAttributeValue(entry.element, kAXValueAttribute as CFString, content as CFString) == .success
        if !assigned || (try? wait(1) { select(walk(app), role, label, nil)?.raw == content ? true : nil }) == nil {
            guard AXUIElementSetAttributeValue(entry.element, kAXFocusedAttribute as CFString, kCFBooleanTrue) == .success else {
                try fail("composer cannot be safely focused or assigned through AX")
            }
            try keyboard(pid, 0, flags: .maskCommand)
            for character in content {
                if character == "\n" || character == "\r\n" {
                    // Shift+Return enters a newline without triggering the Home send shortcut.
                    try keyboard(pid, 36, flags: .maskShift)
                } else {
                    try keyboard(pid, 0, text: Array(String(character).utf16))
                }
            }
        }
        let _: Bool = try wait(8) { select(walk(app), role, label, nil)?.raw == content ? true : nil }
        try write(["valueSha256": sha(content), "valueBytes": content.utf8.count])
        return
    default: try fail("unknown AX command")
    }
    try write(entry.report(privateLabels: false))
}

do { try main() } catch {
    FileHandle.standardError.write(Data("AX procedure: \(error)\n".utf8))
    exit(2)
}
