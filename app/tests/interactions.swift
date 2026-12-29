
// Compile with the production declarations and drive the ordinary AppKit event loop.
setbuf(stdout, nil)
let app = NSApplication.shared
app.setActivationPolicy(.accessory)
app.mainMenu = applicationMenu()
let edit = app.mainMenu!.item(withTitle: "Edit")!.submenu!
for (key, selector) in [("a", "selectAll:"), ("v", "paste:"), ("c", "copy:"), ("x", "cut:"), ("z", "undo:")] {
    precondition(edit.items.contains { $0.keyEquivalent == key && $0.action == NSSelectorFromString(selector)
        && $0.keyEquivalentModifierMask == .command })
}
precondition(edit.item(withTitle: "Redo")!.keyEquivalentModifierMask == [.command, .shift])
UserDefaults.standard.register(defaults: ["projectFilter": allProjects, "jumpToSession": true, "toasts": false])
let board = NSPasteboard.withUniqueName()
let surface = CommandLine.arguments[1]
let sampleCount = Int(CommandLine.arguments[2])!
let strict = CommandLine.arguments[3] == "strict"
// A background, nonactivating test panel should not time App Nap.
let activity = ProcessInfo.processInfo.beginActivity(options: [.userInitiated, .latencyCritical],
                                                      reason: "Measure event and handler latency")
let id = 2000
var didWrite: ((Double, Double) -> Void)?
let store = AppStore { command, concealed in
    let writing = ProcessInfo.processInfo.systemUptime
    let ok = writeClipboardText(command, to: board, concealed: concealed)
    let written = ProcessInfo.processInfo.systemUptime
    if ok { didWrite?(writing, written) }
    return ok
}
var jumps: [Int] = []
let delegate = AppDelegate(store: store, jump: { jumps.append($0.id) })
let input = DispatchQueue(label: "test.mouse", qos: .userInteractive)
var latencies: [Double] = []
var deliveryDelays: [Double] = []
var handlingTimes: [Double] = []
var routingTimes: [Double] = []
var pasteboardTimes: [Double] = []
var copiesBefore = 0
var held: Int32 = -1
var eventStart = 0.0
var delivered = 0.0
var window: NSWindow!
var point = NSPoint.zero
var timeout: DispatchWorkItem?

let monitor = NSEvent.addLocalMonitorForEvents(matching: .leftMouseUp) { event in
    if event.windowNumber == window?.windowNumber {
        eventStart = event.timestamp
        delivered = ProcessInfo.processInfo.systemUptime
    }
    return event
}

func checkHoverThenFinish() {
    guard surface == "toast" else { finish(); return }
    let toast = delegate.toast
    delegate.toastQueue = [1]
    toast.hover(false)
    toast.hover(true)
    // Stay hovered past both the old handoff delay and the normal fade.
    DispatchQueue.main.asyncAfter(deadline: .now() + 2.25) {
        precondition(toast.panel.isVisible && toast.model.content.style == .copied)
        let advance = toast.onTimedOut
        toast.onTimedOut = {
            toast.onTimedOut = advance
            advance?()
            precondition(toast.clipID == 1 && toast.model.content.style == .pending)
            print("Hover held the confirmation and mouse exit advanced to the next command")
            finish()
        }
        toast.hover(false)
    }
}

func finish() {
    didWrite = nil
    let picker = delegate.picker
    precondition(jumps == Array(repeating: id, count: sampleCount), "Expected one Herdr jump per \(surface) copy")
    delegate.copyNewest()
    precondition(jumps.last == 1999 && jumps.count == sampleCount + 1, "Copy newest missed the Herdr app")
    picker.copy(store.row(for: 1998)!, withCD: true)
    precondition(jumps.last == 1998 && jumps.count == sampleCount + 2, "Copy + cd missed the Herdr pane")
    delegate.copyLinked("3f9a2c417be0d5e8")
    precondition(board.string(forType: .string) == "echo test-1997", "Link copied the wrong clip")
    precondition(jumps.last == 1997 && jumps.count == sampleCount + 3, "Link copy missed the Herdr app")
    let writes = board.changeCount
    delegate.copyLinked("0000000000000000")
    precondition(board.changeCount == writes && delegate.toast.model.content.title == "Nothing to copy")
    delegate.jumpEnabled = false
    delegate.toastCopy(store.row(for: id)!)
    picker.copy(store.row(for: 1999)!)
    precondition(jumps.count == sampleCount + 3, "Disabled jump setting was ignored")
    UserDefaults.standard.removeObject(forKey: "jumpToSession")
    store.queue.sync {}
    print("Herdr jumps passed for \(surface), copy newest, Copy + cd, links and the disabled setting")
    // Reopening the picker starts on the newest clip, not on the one selected last time.
    picker.prepare(project: nil, activeDirectory: nil)
    picker.model.selection = 3
    picker.prepare(project: nil, activeDirectory: nil)
    precondition(picker.model.selection == 0 && picker.model.selectedRow?.id == id, "Picker reopened on an old selection")
    let host = delegate.toast.panel.contentView!
    delegate.toast.hide()
    precondition(delegate.toast.panel.contentView === host)
    delegate.toast.show(.info, title: "Agent Clip interaction test", cmd: "")
    precondition(delegate.toast.panel.contentView === host)
    delegate.toast.hide()
    print("Host identity preserved through show/hide/show")

    // Closing a copied toast only dismisses its confirmation. New arrivals
    // must not obscure it, and Option-close still clears the entire burst.
    delegate.toast.panel.ignoresMouseEvents = true
    delegate.toastQueue = []
    delegate.confirmCopy(id, store.row(for: id)!.cmd)
    delegate.toastQueue = [1, 2]
    delegate.showNextToast()
    precondition(delegate.toast.model.content.style == .copied)
    delegate.toast.dismiss(all: false)
    precondition(delegate.toast.clipID == 1 && delegate.toastQueue == [1, 2])
    delegate.toast.dismiss(all: false)
    precondition(delegate.toast.clipID == 2 && delegate.toastQueue == [2])
    delegate.toast.dismiss(all: true)
    precondition(delegate.toastQueue.isEmpty && !delegate.toast.panel.isVisible)
    print("Copied toast preserved the queue across arrival, single close and dismiss all")

    let lock = open(lockURL.path, O_WRONLY)
    precondition(flock(lock, LOCK_EX | LOCK_NB) == 0)
    delegate.menuWillOpen(delegate.menu)
    delegate.menuNeedsUpdate(delegate.menu)
    for state in ["succeeded", "failed", "queued"] {
        picker.perform(store.row(for: id)!, state)
        precondition(store.row(for: id)?.status == state)
    }
    delegate.archive([id])
    precondition(store.row(for: id) == nil && store.undoIDs == [id])
    delegate.undoLastArchive()
    precondition(store.row(for: id) != nil)
    flock(lock, LOCK_UN)
    close(lock)
    store.queue.sync {}
    print("Copy, menu open, done, failed, requeue, archive and undo passed with background-only I/O preconditions")
    delegate.toast.hide()
    precondition(writeClipboardText("test value", to: board, concealed: true))
    precondition(board.string(forType: .string) == "test value")
    precondition(board.types?.contains(concealedType) == true && board.types?.contains(transientType) == true)
    precondition(writeClipboardText("ordinary", to: board))
    precondition(board.types?.contains(concealedType) == false && board.types?.contains(transientType) == false)
    print("Private pasteboard markers applied only to the requested copy")
    board.releaseGlobally()
    ProcessInfo.processInfo.endActivity(activity)
    for (label, samples) in [("mouse-up to pasteboard", latencies), ("input delivery", deliveryDelays),
                             ("handler to pasteboard", handlingTimes), ("event routing", routingTimes),
                             ("pasteboard write", pasteboardTimes)] {
        let values = samples.sorted()
        let median = (values[(values.count - 1) / 2] + values[values.count / 2]) / 2
        let p95 = values[Int(ceil(Double(values.count) * 0.95)) - 1]
        print(String(format: "%@ %@, n=%d, median %.3f ms, p95 %.3f ms, max %.3f ms",
                     surface, label, values.count, median, p95, values.last!))
    }
    // Independent maxima can come from different events. Record the breakdown
    // for the actual slowest click so we know where the outlier came from.
    let slow = latencies.indices.max { latencies[$0] < latencies[$1] }!
    print(String(format: "%@ slowest click %d, delivery %.3f ms, routing %.3f ms, pasteboard %.3f ms",
                 surface, slow + 1, deliveryDelays[slow], routingTimes[slow], pasteboardTimes[slow]))
    print("Interaction checks passed")
    guard latencies.max()! < 2 else {
        print("Interaction gate exceeded 2 ms")
        exit(strict ? 1 : 0)
    }
    print("Interaction gate passed")
    exit(0)
}

func sendClick() {
    eventStart = 0
    copiesBefore = store.row(for: id)!.copies
    if latencies.isEmpty {
        held = open(lockURL.path, O_CREAT | O_WRONLY, 0o600)
        precondition(flock(held, LOCK_EX | LOCK_NB) == 0)
    }
    let number = window.windowNumber
    let location = point
    let sequence = 2 * latencies.count + 1
    func event(_ type: NSEvent.EventType, _ count: Int) -> NSEvent {
        NSEvent.mouseEvent(with: type, location: location, modifierFlags: [], timestamp: ProcessInfo.processInfo.systemUptime,
                           windowNumber: number, context: nil, eventNumber: count, clickCount: 1, pressure: type == .leftMouseDown ? 1 : 0)!
    }
    let limit = DispatchWorkItem { fatalError("No pasteboard write after \(surface) click") }
    timeout = limit
    DispatchQueue.main.asyncAfter(deadline: .now() + 2, execute: limit)
    app.postEvent(event(.leftMouseDown, sequence), atStart: false)
    // Timestamp the release at the source, independently of main-thread scheduling.
    input.asyncAfter(deadline: .now() + 0.04) {
        app.postEvent(event(.leftMouseUp, sequence + 1), atStart: false)
    }
}

didWrite = { writing, written in
    precondition(eventStart > 0 && delivered >= eventStart)
    timeout?.cancel()
    latencies.append((written - eventStart) * 1000)
    deliveryDelays.append((delivered - eventStart) * 1000)
    handlingTimes.append((written - delivered) * 1000)
    routingTimes.append((writing - delivered) * 1000)
    pasteboardTimes.append((written - writing) * 1000)
    DispatchQueue.main.async {
        precondition(board.string(forType: .string) == "echo test-2000")
        precondition(store.row(for: id)?.copies == copiesBefore + 1, "Missing optimistic copy")
        if held >= 0 { flock(held, LOCK_UN); close(held); held = -1 }
        // Each sample starts after the previous background write. The first
        // click still runs under lock contention, and every event is timed
        // from its source on the independent input queue.
        let done = latencies.count == sampleCount
        store.queue.async {
            if done {
                DispatchQueue.main.async { checkHoverThenFinish() }
            } else {
                DispatchQueue.main.asyncAfter(deadline: .now() + 0.10) { sendClick() }
            }
        }
    }
}

func prepare() {
    print("Loaded \(store.rows.count) test clips")
    switch surface {
    case "menu":
        let menu = delegate.menu
        menu.autoenablesItems = false
        delegate.menuNeedsUpdate(menu)
        let row = menu.item(withTag: id)!.view!
        let panel = NSPanel(contentRect: row.bounds, styleMask: [.borderless, .nonactivatingPanel], backing: .buffered, defer: false)
        panel.contentView = row
        panel.ignoresMouseEvents = true
        panel.orderBack(nil)
        window = panel
        point = NSPoint(x: 30, y: 10)
    case "picker":
        // Host the production picker in a nonactivating panel so a benchmark can
        // run without intercepting the user's typing or depending on global focus.
        let picker = delegate.picker
        picker.reload()
        picker.model.query = "#2000"
        let panel = NSPanel(contentRect: NSRect(x: 0, y: 0, width: 660, height: 500),
                            styleMask: [.borderless, .nonactivatingPanel], backing: .buffered, defer: false)
        panel.ignoresMouseEvents = true
        panel.contentView = picker.window.contentView
        panel.orderBack(nil)
        window = panel
        point = NSPoint(x: 125, y: window.contentView!.bounds.height - 100)
    case "toast":
        delegate.toast.panel.ignoresMouseEvents = true
        delegate.toastQueue = [id]
        delegate.showNextToast()
        window = delegate.toast.panel
        point = NSPoint(x: 80, y: 13)
    default: fatalError("Unknown surface")
    }
    window.displayIfNeeded()
    DispatchQueue.main.asyncAfter(deadline: .now() + 0.2) { sendClick() }
}

var started = false
store.onChange = { confirmingCopy in
    delegate.storeChanged(confirmingCopy: confirmingCopy)
    if started && surface == "picker" { delegate.picker.reload() }
    if !started && store.rows.count == 2000 {
        started = true
        DispatchQueue.main.async { prepare() }
    }
}
DispatchQueue.main.async { store.refresh() }
app.run()
