import ApplicationServices
import Darwin
import Foundation

struct MeasurementError: Error, CustomStringConvertible {
    let description: String
}

func monotonic() -> Double {
    Double(DispatchTime.now().uptimeNanoseconds) / 1_000_000_000
}

func hostLoad() -> [Double] {
    var values = [Double](repeating: 0, count: 3)
    let recorded = getloadavg(&values, 3)
    return recorded > 0 ? Array(values.prefix(Int(recorded))) : []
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

final class Desktop {
    let process: Process
    let profile: URL
    let log: URL
    var window: AXUIElement?
    var notificationState: NSNumber?
    var launchedAfterMilliseconds = 0.0

    private init(process: Process, profile: URL, log: URL) {
        self.process = process
        self.profile = profile
        self.log = log
    }

    deinit {
        guard process.isRunning else { return }
        if let window, Self.closeWindow(window) {
            _ = try? wait(3, "Waiting for native close") { process.isRunning ? nil : true }
        }
        if process.isRunning {
            process.terminate()
            _ = try? wait(2, "Waiting for termination") { process.isRunning ? nil : true }
        }
        if process.isRunning {
            _ = kill(process.processIdentifier, SIGKILL)
            _ = try? wait(2, "Waiting for forced cleanup") { process.isRunning ? nil : true }
        }
        if !process.isRunning { process.waitUntilExit() }
    }

    static func launch(
        executable: URL, profile: URL, logs: URL, runName: String, guardSeconds: Int
    ) throws -> Desktop {
        let process = Process()
        let logPath = logs.appendingPathComponent("\(runName).log")
        let log = try openLog(logPath)
        process.executableURL = executable
        process.arguments = ["--data-dir", profile.path, "--close-after-secs", String(guardSeconds)]
        process.standardOutput = log
        process.standardError = log
        let launched = monotonic()
        try process.run()
        let desktop = Desktop(process: process, profile: profile, log: logPath)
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
        desktop.window = window
        desktop.notificationState = state
        guard AXUIElementPerformAction(button, kAXPressAction as CFString) == .success else {
            throw MeasurementError(description: "\(runName) could not press Notifications")
        }
        let _: NSNumber = try wait(5, "\(runName) did not acknowledge the native action") {
            guard let updated = notifications(window),
                  let value = attribute(updated, kAXValueAttribute) as? NSNumber,
                  value != state else { return nil }
            return value
        }
        desktop.launchedAfterMilliseconds = (monotonic() - launched) * 1000
        guard try desktop.runtimeLog().contains(where: { line in
            line.hasPrefix("devworks: runtime booted in ") &&
                line.contains(" at \(profile.path) (recovery:")
        }) else {
            throw MeasurementError(description: "\(runName) lacked a successful runtime boot at its disposable profile")
        }
        return desktop
    }

    func restoreNotifications() throws {
        guard let window, let initial = notificationState,
              let button = notifications(window),
              AXUIElementPerformAction(button, kAXPressAction as CFString) == .success else {
            throw MeasurementError(description: "Could not restore Notifications before idle")
        }
        let _: NSNumber = try wait(5, "Notifications did not return to its pre-action state") {
            guard let button = notifications(window),
                  let state = attribute(button, kAXValueAttribute) as? NSNumber,
                  state == initial else { return nil }
            return state
        }
    }

    private func runtimeLog() throws -> [Substring] {
        try String(contentsOf: log, encoding: .utf8).split(separator: "\n")
    }

    private static func closeWindow(_ window: AXUIElement) -> Bool {
        guard let value = attribute(window, kAXCloseButtonAttribute),
              CFGetTypeID(value) == AXUIElementGetTypeID() else { return false }
        return AXUIElementPerformAction(value as! AXUIElement, kAXPressAction as CFString) == .success
    }

    func close(expectedBoots: Int) throws {
        guard let window, Self.closeWindow(window) else {
            throw MeasurementError(description: "Could not request native window close")
        }
        let _: Bool = try wait(15, "Desktop did not shut down after its window closed") {
            process.isRunning ? nil : true
        }
        process.waitUntilExit()
        guard process.terminationReason == .exit, process.terminationStatus == 0 else {
            throw MeasurementError(description: "Desktop did not exit successfully")
        }
        let lines = try runtimeLog()
        let acknowledged = lines.contains {
            $0.hasPrefix("devworks: window closed (Runtime stopped:") &&
                $0.hasSuffix("resource reconciliation recorded.)")
        }
        let closesOnExit = lines.contains("devworks: window closed (the runtime shutdown completes as the process exits)")
        guard acknowledged || closesOnExit else {
            throw MeasurementError(description: "Desktop exited without a clean runtime close receipt")
        }
        let database = profile.appendingPathComponent("workspace.sqlite")
        let bootCounts = try run("/usr/bin/sqlite3", ["-batch", "-readonly",
            database.absoluteString + "?mode=ro&immutable=1",
            "SELECT count(*) || '|' || sum(shutdown_state = 'Clean' AND stopped_at IS NOT NULL) FROM app_boots"])
        guard bootCounts == "\(expectedBoots)|\(expectedBoots)" else {
            throw MeasurementError(description: "The exact disposable profile did not persist \(expectedBoots) clean boots")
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
    let allocation = try run("/usr/bin/du", ["-sk", bundle.path])
    guard let first = allocation.split(whereSeparator: \.isWhitespace).first,
          let installedKiB = Int(first), installedKiB > 0 else {
        throw MeasurementError(description: "Could not measure the installed app allocation")
    }
    let metadata = try openLog(evidence.appendingPathComponent("environment.jsonl"))
    try writeJSON([
        "os": try run("/usr/bin/sw_vers", []), "hardware": hardware,
        "host": ProcessInfo.processInfo.hostName, "power": try run("/usr/bin/pmset", ["-g", "batt"]),
        "installer": try run("/usr/bin/shasum", ["-a", "256", installer.path]),
        "executable": try run("/usr/bin/shasum", ["-a", "256", executable.path]),
        "installedAllocatedBytes": installedKiB * 1024,
        "dependencies": dependencies, "cache": "ambient OS filesystem cache",
        "ambientLoadAverages": hostLoad(),
        "timer": "monotonic launch call to acknowledged Notifications state change",
    ], to: metadata)
    let profile = evidence.appendingPathComponent("profile", isDirectory: true)
    let launches = try openLog(evidence.appendingPathComponent("launches.jsonl"))
    for repetition in 1...20 {
        let desktop = try Desktop.launch(executable: executable, profile: profile, logs: evidence,
                                         runName: "launch-\(repetition)", guardSeconds: 60)
        try desktop.close(expectedBoots: repetition)
        try writeJSON([
            "repetition": repetition, "pid": desktop.process.processIdentifier,
            "freshProfile": repetition == 1, "interactiveUpperBoundMs": desktop.launchedAfterMilliseconds,
            "exitedCleanly": true, "ambientLoadAverages": hostLoad(),
        ], to: launches)
    }
    let idle = try Desktop.launch(executable: executable, profile: profile, logs: evidence,
                                  runName: "idle", guardSeconds: 720)
    try idle.restoreNotifications()
    Thread.sleep(forTimeInterval: 30)
    let samples = try openLog(evidence.appendingPathComponent("idle.jsonl"))
    var firstSample: Double?
    var elapsed = 0.0
    repeat {
        let tree = try runningTree(idle.process.processIdentifier)
        let sampled = monotonic()
        let origin = firstSample ?? sampled
        firstSample = origin
        elapsed = sampled - origin
        try writeJSON([
            "elapsedSeconds": elapsed, "ambientLoadAverages": hostLoad(),
            "processes": tree.map { ["pid": $0.pid, "parent": $0.parent, "rssKiB": $0.rssKiB,
                                     "cumulativeCpuSeconds": $0.cpuSeconds] as [String: Any] },
        ], to: samples)
        if elapsed < 600 { Thread.sleep(forTimeInterval: min(2, 600 - elapsed)) }
    } while elapsed < 600
    try idle.close(expectedBoots: 21)
    try writeJSON(["idleExitedCleanly": true], to: samples)
}

do {
    try measure()
} catch {
    FileHandle.standardError.write(Data("\(error)\n".utf8))
    exit(1)
}
