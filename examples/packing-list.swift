// A small window to try machand on: swift examples/packing-list.swift
// It stays in the background and saves nothing. Close its window to end it.
import AppKit

final class PackingList: NSObject, NSApplicationDelegate, NSWindowDelegate {
    let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 360, height: 300),
                          styleMask: [.titled, .closable, .miniaturizable], backing: .buffered, defer: false)
    let field = NSTextField(), items = NSStackView(), packed = NSTextField(labelWithString: "")

    func applicationDidFinishLaunching(_: Notification) {
        field.placeholderString = "New item"
        field.setAccessibilityLabel("New item")
        field.widthAnchor.constraint(equalToConstant: 240).isActive = true
        let top = NSStackView(views: [field, NSButton(title: "Add", target: self, action: #selector(add))])
        items.orientation = .vertical
        items.alignment = .leading
        for name in ["Tent", "Rain jacket", "Headlamp"] { insert(name) }
        (items.views[0] as? NSButton)?.state = .on
        let all = NSStackView(views: [top, items, packed])
        all.orientation = .vertical
        all.alignment = .leading
        all.spacing = 16
        all.edgeInsets = NSEdgeInsets(top: 20, left: 20, bottom: 20, right: 20)
        window.contentView = all
        window.title = "Packing list"
        window.delegate = self
        window.center()
        window.orderBack(nil)
        count()
    }

    func insert(_ name: String) {
        items.addArrangedSubview(NSButton(checkboxWithTitle: name, target: self, action: #selector(count)))
    }

    @objc func add() {
        guard !field.stringValue.isEmpty else { return }
        insert(field.stringValue)
        field.stringValue = ""
        count()
    }

    @objc func count() {
        let boxes = items.views.compactMap { $0 as? NSButton }
        packed.stringValue = "\(boxes.filter { $0.state == .on }.count) of \(boxes.count) packed"
    }

    func windowWillClose(_: Notification) { NSApp.terminate(nil) }
}

let app = NSApplication.shared, list = PackingList()
app.setActivationPolicy(.accessory)
app.delegate = list
app.run()
