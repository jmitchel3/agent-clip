
// Concatenated with production declarations. Uses a private named pasteboard served by macOS.
setbuf(stdout, nil)
let app = NSApplication.shared
app.setActivationPolicy(.accessory)
UserDefaults.standard.register(defaults: ["projectFilter": allProjects, "jumpToSession": false, "toasts": false])
let board = NSPasteboard.withUniqueName()
var releasedAt: UInt64 = 0
var writtenAt: UInt64 = 0
let store = AppStore { command in
    let wrote = writeClipboardText(command, to: board)
    writtenAt = DispatchTime.now().uptimeNanoseconds
    return wrote
}
let delegate = AppDelegate(store: store)
var publications = 0
store.onChange = {
    publications += 1
    delegate.storeChanged()
}
func pump(_ condition: () -> Bool) {
    let deadline = Date().addingTimeInterval(10)
    while !condition() && Date() < deadline { RunLoop.main.run(until: Date().addingTimeInterval(0.002)) }
    precondition(condition(), "Timed out waiting for a store snapshot")
}
store.refresh()
pump { store.rows.count == 2000 }
print("Loaded 2,000 test clips")
let id = 2000
let expected = "echo test-2000"
let picker = delegate.picker
picker.reload()
let menu = delegate.menu
menu.autoenablesItems = false
delegate.menuNeedsUpdate(menu)
let menuIndex = menu.indexOfItem(withTag: id)
precondition(menuIndex >= 0)
let fd = open(lockURL.path, O_CREAT | O_WRONLY, 0o600)
precondition(flock(fd, LOCK_EX | LOCK_NB) == 0)
var samples: [String: [Double]] = [:]

func measure(_ label: String, _ action: () -> Void) {
    let before = publications
    writtenAt = 0
    releasedAt = DispatchTime.now().uptimeNanoseconds
    action()
    guard writtenAt >= releasedAt && board.string(forType: .string) == expected else { fatalError("Copy failed for \(label)") }
    samples[label, default: []].append(Double(writtenAt - releasedAt) / 1e6)
    precondition(publications > before && store.row(for: id)?.status == "copied", "Copy was not optimistic")
}

// The lock stays held across the first real NSMenu dispatch and its UI confirmation.
measure("menu") { menu.performActionForItem(at: menuIndex) }
precondition(flock(fd, LOCK_UN) == 0)
close(fd)
pump { publications >= 3 }
let host = delegate.toast.panel.contentView!
delegate.toast.hide()
precondition(delegate.toast.panel.contentView === host)
delegate.toast.show(.info, title: "Agent Clip interaction test", cmd: "")
precondition(delegate.toast.panel.contentView === host)
delegate.toast.hide()
print("Host identity preserved through show/hide/show")

for _ in 0..<12 {
    measure("menu") { menu.performActionForItem(at: menuIndex) }
    measure("picker") { picker.copy(id) }
    delegate.toastQueue = [id]
    delegate.showNextToast()
    measure("toast") { delegate.toast.onClick!() }
    // Let the serial writer settle between bursts so the next batch includes disk activity.
    let projected = store.row(for: id)
    pump { store.row(for: id) !== projected }
}

let held = open(lockURL.path, O_WRONLY)
precondition(flock(held, LOCK_EX | LOCK_NB) == 0)
delegate.menuNeedsUpdate(menu)
for state in ["succeeded", "failed", "queued"] {
    picker.perform(id, state)
    precondition(store.row(for: id)?.status == state)
}
delegate.archive([id])
precondition(store.row(for: id) == nil && store.undoIDs == [id])
delegate.undoLastArchive()
precondition(store.row(for: id) != nil)
flock(held, LOCK_UN)
close(held)
store.queue.sync {}
print("Copy, menu open, done, failed, requeue, archive and undo passed with background-only I/O preconditions")
delegate.toast.hide()
board.releaseGlobally()
for label in samples.keys.sorted() {
    let values = samples[label]!.sorted()
    print(String(format: "%@ action to macOS pasteboard, n=%d, median %.3f ms, p95 %.3f ms, max %.3f ms",
                 label, values.count, values[values.count / 2], values[Int(Double(values.count - 1) * 0.95)], values.last!))
}
precondition(samples.values.allSatisfy { $0.max()! < 2 }, "Click-to-clipboard exceeded 2 ms")
