import AppKit

// The desktop driver only sees the shell's own windows. Query the helper
// from this test bundle directly, without touching any installed instance.
let helper = URL(fileURLWithPath: FileManager.default.currentDirectoryPath)
    .appendingPathComponent("SynaraShell.app/Contents/Helpers/synara-appsnap-helper").standardizedFileURL
let action = CommandLine.arguments[1]
let target = CommandLine.arguments[2]

func attribute(_ node: AXUIElement, _ name: String) -> AnyObject? {
    var value: CFTypeRef?
    AXUIElementCopyAttributeValue(node, name as CFString, &value)
    return value
}

var labels: [String] = []
func find(_ node: AXUIElement) -> AXUIElement? {
    let role = attribute(node, "AXRole") as? String
    if action == "fill" && (role == "AXTextArea" || role == "AXTextField") { return node }
    for name in ["AXDescription", "AXTitle", "AXValue"] {
        if let label = attribute(node, name) as? String, !label.isEmpty {
            labels.append(label)
            if label == target && (action == "read" || role == "AXButton") { return node }
        }
    }
    for child in attribute(node, "AXChildren") as? [AXUIElement] ?? [] {
        if let match = find(child) { return match }
    }
    return nil
}

let deadline = Date().addingTimeInterval(5)
repeat {
    labels.removeAll()
    for app in NSWorkspace.shared.runningApplications where app.executableURL?.standardizedFileURL.path == helper.path {
        if action == "terminate" {
            exit(app.forceTerminate() ? 0 : 1)
        }
        let root = AXUIElementCreateApplication(app.processIdentifier)
        for window in attribute(root, "AXWindows") as? [AXUIElement] ?? [] {
            guard let node = find(window) else { continue }
            switch action {
            case "read": exit(0)
            case "press":
                if AXUIElementPerformAction(node, kAXPressAction as CFString) == .success { exit(0) }
            case "fill":
                if AXUIElementSetAttributeValue(node, kAXValueAttribute as CFString, target as CFString) == .success { exit(0) }
            default: exit(2)
            }
        }
    }
    RunLoop.current.run(until: Date().addingTimeInterval(0.05))
} while Date() < deadline
print("Island action failed", action, target, labels)
exit(1)
