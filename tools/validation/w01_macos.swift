import ApplicationServices
import Foundation

struct MeasurementError: Error, CustomStringConvertible {
    let description: String
}

func monotonic() -> Double {
    Double(DispatchTime.now().uptimeNanoseconds) / 1_000_000_000
}

func run(_ executable: String, _ arguments: [String]) throws -> String {
    let process = Process()
    let output = Pipe()
    process.executableURL = URL(fileURLWithPath: executable)
    process.arguments = arguments
    process.standardOutput = output
    try process.run()
    let bytes = output.fileHandleForReading.readDataToEndOfFile()
    process.waitUntilExit()
    guard process.terminationStatus == 0 else {
        throw MeasurementError(description: "\(executable) exited with \(process.terminationStatus)")
    }
    return String(decoding: bytes, as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
}

func writeJSON(_ value: [String: Any], to file: FileHandle) throws {
    let bytes = try JSONSerialization.data(withJSONObject: value, options: [.sortedKeys])
    try file.write(contentsOf: bytes + Data([10]))
}

func attribute(_ element: AXUIElement, _ name: String) -> CFTypeRef? {
    var value: CFTypeRef?
    guard AXUIElementCopyAttributeValue(element, name as CFString, &value) == .success else {
        return nil
    }
    return value
}

func elements(_ element: AXUIElement, _ name: String) -> [AXUIElement] {
    attribute(element, name) as? [AXUIElement] ?? []
}

func notifications(_ element: AXUIElement, depth: Int = 0) -> AXUIElement? {
    if attribute(element, kAXTitleAttribute) as? String == "Notifications",
       attribute(element, kAXRoleAttribute) as? String == kAXCheckBoxRole {
        return element
    }
    guard depth < 8 else { return nil }
    for child in elements(element, kAXChildrenAttribute) {
        if let button = notifications(child, depth: depth + 1) { return button }
    }
    return nil
}

func wait<T>(_ seconds: Double, _ message: String, _ probe: () -> T?) throws -> T {
    let deadline = monotonic() + seconds
    repeat {
        if let result = probe() { return result }
        Thread.sleep(forTimeInterval: 0.01)
    } while monotonic() < deadline
    throw MeasurementError(description: message)
}

func openLog(_ path: URL) throws -> FileHandle {
    FileManager.default.createFile(atPath: path.path, contents: nil)
    return try FileHandle(forWritingTo: path)
}

struct Desktop {
    let process: Process
    let window: AXUIElement
    let launchedAfterMilliseconds: Double
    let initialBuild: Bool

    static func launch(
        executable: URL, profile: URL, logs: URL, runName: String, guardSeconds: Int, clean: Bool
    ) throws -> Desktop {
        let process = Process()
        let log = try openLog(logs.appendingPathComponent("\(runName).log"))
        process.executableURL = executable
        process.arguments = ["--data-dir", profile.path, "--close-after-secs", String(guardSeconds)]
        process.standardOutput = log
        process.standardError = log
        let launched = monotonic()
        try process.run()
        let app = AXUIElementCreateApplication(process.processIdentifier)
        AXUIElementSetMessagingTimeout(app, 0.15)
        let pair: (AXUIElement, AXUIElement, NSNumber) = try wait(35, "\(runName) lacked a native Notifications control") {
            for window in elements(app, kAXWindowsAttribute) {
                if let button = notifications(window),
                   let state = attribute(button, kAXValueAttribute) as? NSNumber {
                    return (window, button, state)
                }
            }
            return nil
        }
        let (window, button, state) = pair
        guard AXUIElementPerformAction(button, kAXPressAction as CFString) == .success else {
            throw MeasurementError(description: "\(runName) could not press Notifications")
        }
        let _: NSNumber = try wait(5, "\(runName) did not acknowledge the native action") {
            guard let updated = notifications(window),
                  let value = attribute(updated, kAXValueAttribute) as? NSNumber,
                  value != state else { return nil }
            return value
        }
        return Desktop(process: process, window: window,
                       launchedAfterMilliseconds: (monotonic() - launched) * 1000,
                       initialBuild: clean)
    }

    func close() throws {
        guard let value = attribute(window, kAXCloseButtonAttribute),
              CFGetTypeID(value) == AXUIElementGetTypeID(),
              AXUIElementPerformAction(value as! AXUIElement, kAXPressAction as CFString) == .success else {
            throw MeasurementError(description: "Could not request native window close")
        }
        let _: Bool = try wait(15, "Desktop did not shut down after its window closed") {
            process.isRunning ? nil : true
        }
        process.waitUntilExit()
        guard process.terminationReason == .exit, process.terminationStatus == 0 else {
            throw MeasurementError(description: "Desktop did not exit successfully")
        }
    }
}

struct Sample {
    let pid: Int32
    let parent: Int32
    let rssKiB: Int
    let cpuSeconds: Double
}

func runningTree(_ root: Int32) throws -> [Sample] {
    let lines = try run("/bin/ps", ["-axo", "pid=,ppid=,rss=,time="]).split(separator: "\n")
    let processes = lines.compactMap { line -> Sample? in
        let fields = line.split(whereSeparator: \.isWhitespace)
        guard fields.count == 4, let pid = Int32(fields[0]), let parent = Int32(fields[1]),
              let rss = Int(fields[2]) else { return nil }
        let clock = fields[3].split(separator: ":").compactMap { Double($0) }
        guard (2...3).contains(clock.count) else { return nil }
        return Sample(pid: pid, parent: parent, rssKiB: rss,
                      cpuSeconds: clock.reduce(0) { $0 * 60 + $1 })
    }
    guard let first = processes.first(where: { $0.pid == root }) else {
        throw MeasurementError(description: "Installed desktop disappeared during idle observation")
    }
    let children = Dictionary(grouping: processes, by: \.parent)
    var tree = [first]
    var index = 0
    while index < tree.count {
        tree.append(contentsOf: children[tree[index].pid] ?? [])
        index += 1
    }
    return tree
}

func measure() throws {
    guard CommandLine.arguments.count == 4, AXIsProcessTrusted() else {
        throw MeasurementError(description: "Use Accessibility-enabled terminal: w01 APP_BUNDLE INSTALLER NEW_EVIDENCE_DIR")
    }
    let arguments = CommandLine.arguments
    let bundle = URL(fileURLWithPath: arguments[1], isDirectory: true)
    let installer = URL(fileURLWithPath: arguments[2])
    let evidence = URL(fileURLWithPath: arguments[3], isDirectory: true)
    let files = FileManager.default
    try files.createDirectory(at: evidence, withIntermediateDirectories: false)
    guard let executable = Bundle(url: bundle)?.executableURL else {
        throw MeasurementError(description: "The installed app bundle has no executable")
    }
    _ = try run("/usr/bin/codesign", ["--verify", "--deep", "--strict", bundle.path])
    let hardware = try run("/usr/sbin/sysctl", ["machdep.cpu.brand_string", "hw.physicalcpu", "hw.logicalcpu", "hw.memsize"])
    let dependencies = try run("/usr/bin/otool", ["-L", executable.path])
    let rss = try run("/usr/bin/du", ["-sk", bundle.path])
    let metadata = try openLog(evidence.appendingPathComponent("environment.jsonl"))
    try writeJSON([
        "os": try run("/usr/bin/sw_vers", []), "hardware": hardware,
        "host": ProcessInfo.processInfo.hostName, "power": try run("/usr/bin/pmset", ["-g", "batt"]),
        "installer": try run("/usr/bin/shasum", ["-a", "256", installer.path]),
        "executable": try run("/usr/bin/shasum", ["-a", "256", executable.path]),
        "installedAllocatedBytes": (Int(rss.split(whereSeparator: \.isWhitespace).first ?? "") ?? 0) * 1024,
        "dependencies": dependencies, "cache": "ambient OS filesystem cache",
        "timer": "monotonic launch call to acknowledged Notifications state change",
    ], to: metadata)
    let profile = evidence.appendingPathComponent("profile", isDirectory: true)
    let launches = try openLog(evidence.appendingPathComponent("launches.jsonl"))
    for repetition in 1...20 {
        let desktop = try Desktop.launch(executable: executable, profile: profile, logs: evidence,
                                         runName: "launch-\(repetition)", guardSeconds: 60, clean: repetition == 1)
        try desktop.close()
        try writeJSON([
            "repetition": repetition, "pid": desktop.process.processIdentifier,
            "freshProfile": desktop.initialBuild, "interactiveUpperBoundMs": desktop.launchedAfterMilliseconds,
            "exitedCleanly": true,
        ], to: launches)
    }
    let idle = try Desktop.launch(executable: executable, profile: profile, logs: evidence,
                                  runName: "idle", guardSeconds: 720, clean: false)
    if let button = notifications(idle.window) {
        guard AXUIElementPerformAction(button, kAXPressAction as CFString) == .success else {
            throw MeasurementError(description: "Could not restore the desktop before idle")
        }
    }
    Thread.sleep(forTimeInterval: 30)
    let samples = try openLog(evidence.appendingPathComponent("idle.jsonl"))
    let started = monotonic()
    var elapsed = 0.0
    repeat {
        let tree = try runningTree(idle.process.processIdentifier)
        elapsed = monotonic() - started
        try writeJSON([
            "elapsedSeconds": elapsed,
            "processes": tree.map { ["pid": $0.pid, "parent": $0.parent, "rssKiB": $0.rssKiB,
                                     "cumulativeCpuSeconds": $0.cpuSeconds] as [String: Any] },
        ], to: samples)
        if elapsed < 600 { Thread.sleep(forTimeInterval: min(2, 600 - elapsed)) }
    } while elapsed < 600
    try idle.close()
    try writeJSON(["idleExitedCleanly": true], to: samples)
}

do {
    try measure()
} catch {
    FileHandle.standardError.write(Data("\(error)\n".utf8))
    exit(1)
}
