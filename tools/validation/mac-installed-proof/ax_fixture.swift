import AppKit

final class App: NSObject, NSApplicationDelegate {
    var window: NSWindow?
    let status = NSTextField(labelWithString: "Pending")

    func applicationDidFinishLaunching(_ notification: Notification) {
        let window = NSWindow(contentRect: CGRect(x: 200, y: 200, width: 420, height: 180),
                              styleMask: [.titled, .closable], backing: .buffered, defer: false)
        window.title = "DW-472 synthetic AX protocol"
        let stack = NSStackView()
        stack.orientation = .vertical
        let text = NSTextField(string: "")
        text.setAccessibilityLabel("Synthetic text")
        text.widthAnchor.constraint(equalToConstant: 280).isActive = true
        stack.addArrangedSubview(text)
        stack.addArrangedSubview(NSButton(title: "Change state", target: self, action: #selector(changeState)))
        stack.addArrangedSubview(status)
        window.contentView = stack
        self.window = window
        window.makeKeyAndOrderFront(nil)
    }

    @objc func changeState() { status.stringValue = "Confirmed" }
    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { true }
}

let app = NSApplication.shared
let delegate = App()
app.delegate = delegate
app.setActivationPolicy(.accessory)
app.run()
