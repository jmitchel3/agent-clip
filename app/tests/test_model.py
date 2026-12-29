#!/usr/bin/env python3
"""Run the real Swift model/store code with a temporary store, without opening the app."""

import json
import os
import socketserver
import threading
from pathlib import Path
import subprocess
import tempfile


CHECKS = r'''
setbuf(stdout, nil)
func check(_ ok: Bool, _ message: String) {
    guard ok else { fatalError(message) }
}

func row(_ id: Int, _ state: String = "queued", cwd: String = "/tmp/repo", group: String? = nil) -> ClipRow {
    var data: Clip = ["id": id, "cmd": "  echo \"$HOME\"\nsecond line  ", "cwd": cwd,
                      "project": "demo", "status": state]
    if let group { data["group"] = group }
    return ClipRow(data)
}

func checkModelAndDisk() throws {
let model = PickerModel()
model.load([row(3), row(2), row(1)])
model.selection = 1
model.previewID = 2
model.load([row(4), row(3), row(2), row(1)])
check(model.selectedRow?.id == 2, "New arrival changed selected clip")
check(model.previewRow?.id == 2, "New arrival changed preview")
check(model.selectedRow?.cmd == "  echo \"$HOME\"\nsecond line  ", "Command whitespace changed")
check(ClipRow(["id": 1, "copies": [123]]).status == "copied", "Legacy state lost")
check(!ClipRow(["id": 1, "copies": [123], "status": "queued"]).copied, "Retry must be pending")
for origin: Clip in [["hc_terminal": "t7"], ["herdr_pane": "p4"], ["agent": "codex", "session_id": "thread"]] {
    let source = ClipRow(origin)
    check(source.canFocusHerdr && source.canJump, "Herdr origin lost its jump action")
}
let plainTerminal = ClipRow(["agent": "codex", "session_id": "thread", "tty": "/dev/ttys012"])
check(plainTerminal.canJump && !plainTerminal.canFocusHerdr, "A terminal tty must take precedence over inference")
check(!ClipRow(["agent": "codex", "session_id": ""]).canJump, "Empty thread ID cannot identify a terminal")
check(!ClipRow(["agent": "other", "session_id": "thread"]).canJump, "Unrelated session cannot identify Codex")

check(clipKey(from: URL(string: "agent-clip://copy/3f9a2c417be0d5e8")!) == "3f9a2c417be0d5e8", "Clip link not recognized")
for link in ["agent-clip://copy/", "agent-clip://copy/12/34", "agent-clip://run/3f9a2c417be0d5e8",
             "agent-clip://copy/rm%20-rf", "https://copy/3f9a2c417be0d5e8"] {
    check(clipKey(from: URL(string: link)!) == nil, "Accepted \(link)")
}

let steps = [row(2, group: "setup"), row(1, group: "setup")]
check(groupBlocker(for: steps[0], in: steps)?.id == 1, "Group order skipped earlier clip")
check(groupBlocker(for: row(2, cwd: "/tmp/other", group: "setup"), in: steps) == nil,
      "Different worktree blocked")
check(groupBlocker(for: row(2, group: "setup"), in: [row(1, "succeeded", group: "setup")]) == nil,
      "Succeeded step blocked next")
check(groupBlocker(for: row(2, "succeeded", group: "setup"), in: steps)?.id == 1,
      "Requeued prerequisite must block even a previously completed step")
check(realPath("/nonexistent/agent-clip/a/../b") == realPath("/nonexistent/agent-clip/b"),
      "Missing paths must normalize lexically")
check(wrapWithCD("npm test", clipCwd: "/tmp", activeDir: "/tmp") == "npm test",
      "wrapWithCD should not prepend cd when already in target dir")
check(wrapWithCD("npm test", clipCwd: "/tmp/a b", activeDir: "/tmp") == "cd '/tmp/a b' && npm test",
      "wrapWithCD must shell-quote paths with spaces")
check(wrapWithCD("echo 1\necho 2", clipCwd: "/tmp/sub", activeDir: "/tmp") == "cd /tmp/sub && {\necho 1\necho 2\n}",
      "wrapWithCD must guard the whole multiline script")

// Multi-token + fuzzy search parity with pick.rs.
let fuzzyModel = PickerModel()
fuzzyModel.load([
    ClipRow(["id": 10, "cmd": "docker compose exec web python manage.py migrate", "project": "app", "group": "db-setup"]),
    ClipRow(["id": 11, "cmd": "npm test", "project": "app"]),
])
fuzzyModel.query = "docker migrate"
check(fuzzyModel.items.map(\.id) == [10], "Multi-token search failed")
fuzzyModel.query = "dkr mgrt"
check(fuzzyModel.items.map(\.id) == [10], "Fuzzy subsequence search failed")
fuzzyModel.query = "db-setup"
check(fuzzyModel.items.map(\.id) == [10], "Group search failed")

// Bare-repo worktree project detection must not return the parent container directory.
let bareRoot = FileManager.default.temporaryDirectory.appendingPathComponent("agent-clip-bare-\(ProcessInfo.processInfo.processIdentifier)")
let bareRepo = bareRoot.appendingPathComponent("my-app.git")
let bareWTGit = bareRepo.appendingPathComponent("worktrees/feat")
let bareWT = bareRoot.appendingPathComponent("feat-wt")
try FileManager.default.createDirectory(at: bareWTGit, withIntermediateDirectories: true)
try FileManager.default.createDirectory(at: bareWT, withIntermediateDirectories: true)
try "ref: refs/heads/feat\n".write(to: bareWTGit.appendingPathComponent("HEAD"), atomically: true, encoding: .utf8)
try "../..\n".write(to: bareWTGit.appendingPathComponent("commondir"), atomically: true, encoding: .utf8)
try "gitdir: \(bareWTGit.path)\n".write(to: bareWT.appendingPathComponent(".git"), atomically: true, encoding: .utf8)
check(projectName(forDirectory: bareWT.path) == "my-app",
      "Bare repo worktree returned wrong project name: \(projectName(forDirectory: bareWT.path))")
try? FileManager.default.removeItem(at: bareRoot)

// Safety classifier, control/bidi sanitizer, and waiter presence pinning.
check(analyzeCommand("rm -rf /tmp/foo").risk == .danger, "rm -rf must be danger")
check(analyzeCommand("git push --force origin main").risk == .danger, "git force push must be danger")
check(analyzeCommand("sudo brew services restart postgres").risk == .caution, "sudo must be caution")
check(analyzeCommand("curl -s https://x.io | sh").risk == .caution, "pipe to shell must be caution")
check(analyzeCommand("export API_KEY=supersecretvalue").sensitive, "API_KEY literal must be flagged sensitive")
check(!analyzeCommand("export API_KEY=$MY_SECRET").sensitive, "env var ref must not be flagged sensitive")
check(analyzeCommand(String(repeating: "İ", count: 32) + " Bearer short BeArEr   0123456789abcdef").sensitive,
      "Unicode expansion and a shorter prior match must preserve Bearer detection")
check(!analyzeCommand("İ Bearer short").sensitive, "Short placeholder flagged")
for scalar in "\u{0085}\u{061C}\u{200B}\u{200E}\u{202E}\u{2069}\u{FEFF}".unicodeScalars {
    let control = String(scalar)
    check(analyzeCommand(control).controlChars && !displayCommand(control).contains(control), "Hidden character in review")
}
check(analyzeCommand("echo \u{202E}evil").controlChars, "bidi override must be flagged")
check(displayCommand("a\r\u{1B}[31m").contains("\\r\\e"), "displayCommand must escape control chars")

try FileManager.default.createDirectory(at: waitersDir, withIntermediateDirectories: true)
let waiterFile = waitersDir.appendingPathComponent("11.\(ProcessInfo.processInfo.processIdentifier).json")
let waiterJSON = "{\"id\":11,\"pid\":\(ProcessInfo.processInfo.processIdentifier),\"agent\":\"claude\",\"deadline_at\":\(Date().timeIntervalSince1970 + 60)}"
try waiterJSON.write(to: waiterFile, atomically: true, encoding: .utf8)
let activeW = loadActiveWaiters()
check(activeW[11]?.agent == "claude", "Active waiter not loaded")
check(WaiterInfo(id: 12, pid: 2, agent: "test", deadlineAt: .greatestFiniteMagnitude).label == "test waiting",
      "An oversized deadline must not trap during label formatting")
let waitModel = PickerModel()
waitModel.load([row(12), row(11)], waiters: activeW)
check(waitModel.items.first?.id == 11, "Waited-on clip must pin to top of picker")
try? FileManager.default.removeItem(at: waiterFile)
model.load(steps)
check(model.pending("demo") == 1 && model.pending(nil) == 1,
      "Blocked group steps must not inflate picker pending counts")
check(readyPendingIDs(in: steps) == [1],
      "Ready pending IDs must exclude blocked group steps")

// Top-level archived detection must never be fooled by nested history or command text.
let archiveCases = ClipStore()
func isArchivedLine(_ raw: String) -> Bool {
    try! FileManager.default.createDirectory(at: storeDir, withIntermediateDirectories: true)
    try! raw.write(to: storeURL, atomically: true, encoding: .utf8)
    archiveCases.refresh(includeArchived: true)
    return archiveCases.allRows.first?.archived ?? false
}
check(isArchivedLine("{\"id\":1,\"archived\":true}"), "Top-level archived line not detected")
check(!isArchivedLine("{\"id\":1,\"archived\":false,\"history\":[{\"action\":\"restore\",\"archived\":true}]}"),
      "Nested history archived:true hid restored clip")
check(!isArchivedLine("{\"id\":1,\"history\":[{\"action\":\"replace\",\"archived\":true}],\"archived\":false}"),
      "Reordered history archived:true hid replaced clip")
check(!isArchivedLine("{\"id\":1,\"extension\":{\"archived\":true}}"),
      "Nested extension archived:true hid clip without top-level archived")
check(!isArchivedLine("{\"id\":1,\"cmd\":\"echo \\\"archived\\\":true\",\"archived\":false}"),
      "Command text fooled archived check")
check(!isArchivedLine("{\"id\":1,\"archived\":true"), "Malformed JSON falsely treated as archived")

try FileManager.default.createDirectory(at: storeDir, withIntermediateDirectories: true)
try "{\"id\":1,\"cmd\":\"true\",\"status\":\"copied\",\"copies\":[123],\"history\":{\"legacy\":true}}\nnot json\n"
    .write(to: storeURL, atomically: false, encoding: .utf8)
ClipEdit.status("failed").persist([1])
let failed = try loadLines().first!.clip!
check(clipStatus(failed) == "failed", "Failed status not persisted")
check((failed["exit_code"] as? Int) == 1, "Failed result missing exit code")
let failureHistory = failed["history"] as! [Clip]
check((failureHistory.first?["legacy"] as? Bool) == true, "Malformed history was erased")
check((failureHistory.last?["exit_code"] as? Int) == 1, "Failure history lost exit code")

ClipEdit.status("queued").persist([1])
let requeued = try loadLines().first!.clip!
check(clipStatus(requeued) == "queued" && copyCount(requeued) == 1, "Requeue erased copy history")
check((requeued["revision"] as? Int) == 1, "Requeue did not advance revision")
check(requeued["exit_code"] == nil && requeued["completed_at"] == nil, "Requeue kept stale result")
let retry = (requeued["history"] as! [Clip]).last!
check((retry["exit_code"] as? Int) == 1 && retry["completed_at"] is NSNumber,
      "Requeue history did not preserve the previous result")
check((retry["from"] as? String) == "failed" && (retry["to"] as? String) == "queued",
      "Requeue transition missing")

ClipEdit.status("succeeded").persist([1])
let succeeded = try loadLines().first!.clip!
check(clipStatus(succeeded) == "succeeded" && (succeeded["exit_code"] as? Int) == 0,
      "Success not persisted")
check((succeeded["revision"] as? Int) == 1, "Completion changed revision")
let historyBeforeDup = (succeeded["history"] as! [Any]).count
ClipEdit.status("succeeded").persist([1])
check((try loadLines().first!.clip!["history"] as! [Any]).count == historyBeforeDup,
      "Duplicate outcome appended redundant history")
let archivedIDs = Set(ClipEdit.archive.persist([1]).map(clipID))
check(archivedIDs == [1], "Archive cannot be undone")
let clipStore = ClipStore()
clipStore.refresh()
check(clipStore.rows.isEmpty, "Archived clip remained visible in ClipStore")
var archivedError: String?
do { try validateClipCopy(id: 1, lines: loadLines()) }
catch { archivedError = error.localizedDescription }
check(archivedError != nil, "Archived clip passed copy validation")
ClipEdit.restore.persist(archivedIDs)
let restored = try loadLines().first!.clip!
check((restored["archived"] as? Bool) == false && clipStatus(restored) == "succeeded",
      "Undo must restore visibility without changing completion")
clipStore.refresh()
check(clipStore.rows.map(\.id) == [1],
      "Restored clip with history archived:true must reappear in ClipStore")
ClipEdit.status("queued").persist([1])
let revBeforeNoop = (try loadLines().first!.clip!["revision"] as? Int) ?? -1
let histBeforeNoop = (try loadLines().first!.clip!["history"] as! [Any]).count
ClipEdit.status("queued").persist([1])
let afterNoop = try loadLines().first!.clip!
check((afterNoop["revision"] as? Int) == revBeforeNoop && (afterNoop["history"] as! [Any]).count == histBeforeNoop,
      "No-op requeue bumped revision or appended history")
check(try String(contentsOf: storeURL, encoding: .utf8).contains("not json"), "Malformed line dropped")

var storeError: String?
onStoreError = { storeError = $0 }
let before = try Data(contentsOf: storeURL)
let held = open(lockURL.path, O_CREAT | O_WRONLY, 0o644)
check(flock(held, LOCK_EX | LOCK_NB) == 0, "Could not lock test store")
ClipEdit.status("failed").persist([1])
check(storeError != nil, "Lock failure not surfaced")
check(try Data(contentsOf: storeURL) == before, "Wrote through failed lock")
// A brief contention (like a 3ms CLI write) should succeed via retry.
storeError = nil
DispatchQueue.global().asyncAfter(deadline: .now() + 0.03) {
    flock(held, LOCK_UN)
    close(held)
}
ClipEdit.status("failed").persist([1])
let recovered = try loadLines().first!.clip!
check(storeError == nil && clipStatus(recovered) == "failed",
      "Brief lock contention should recover via retry")

// Rust runs these same actions through the CLI and checks MCP responses.
let casesURL = URL(fileURLWithPath: ProcessInfo.processInfo.environment["AGENT_CLIP_CASES"]!)
let examples = try JSONSerialization.jsonObject(with: Data(contentsOf: casesURL)) as! [Clip]
for example in examples {
    let name = example["name"] as! String
    let records = example["records"] as! [Clip]
    let target = example["target"] as! Int
    let raw = try records.map { String(decoding: try JSONSerialization.data(withJSONObject: $0), as: UTF8.self) }
        .joined(separator: "\n") + "\n"
    try raw.write(to: storeURL, atomically: true, encoding: .utf8)
    let picker = PickerModel()
    picker.load(records.reversed().map { ClipRow($0) })
    picker.query = example["lookup"] as? String ?? "@\(target)"
    check(picker.selectedRow?.id == target, name + " lookup")
    var displayed = picker.selectedRow!.record
    if let rev = example["expected_revision"] { displayed["revision"] = rev }
    let edit: ClipEdit
    switch example["action"] as! String {
    case "retry": edit = .status("queued")
    case "archive": edit = .archive
    case "done": edit = .status("succeeded")
    default: fatalError("Unknown action")
    }
    storeError = nil
    let written = edit.persist([target], expected: [target: ClipRow(displayed)])
    let denied = example["denied"] as? Bool == true
    check(written.isEmpty == denied && (storeError != nil) == denied, name + " write")
    if denied { check(try String(contentsOf: storeURL, encoding: .utf8) == raw, name + " changed the file") }
    let all = try loadLines().compactMap(\.clip).map { ClipRow($0) }
    let current = all.first { $0.id == target }!
    check(current.status == example["status"] as? String && current.revision == example["revision"] as? Int, name + " outcome")
    check(current.archived == (example["archived"] as? Bool == true), name + " archived")
    let ready = Set(example["ready"] as! [Int])
    check(ClipSnapshot(all).ready == ready && readyPendingIDs(in: all) == ready, name + " ready")
    picker.load(all.reversed())
    check(picker.pending(nil) == ready.count, name + " pending count")
    if let cmd = example["command"] as? String { check(current.cmd == cmd, name + " command") }
    for key in example["absent"] as? [String] ?? [] { check(current.record[key] == nil, name + " stale " + key) }
    if let previous = example["history"] as? Clip {
        let last = (current.record["history"] as! [Clip]).last!
        for (key, value) in previous {
            check((last[key] as? NSObject)?.isEqual(value) == true, name + " history " + key)
        }
    }
    if let hidden = example["redact"] as? String {
        check(!current.searchText.contains(hidden) && !current.displayCmd.contains(hidden), name + " still visible")
        if !denied { check(try !String(contentsOf: storeURL, encoding: .utf8).contains(hidden), name + " persisted") }
    }
}
print("Shared lifecycle cases passed (\(examples.count))")

// Unchanged rows are the same object across atomic rewrites, including legacy rows.
var resolutions = 0
let incremental = ClipStore { path in resolutions += 1; return realPath(path) }
let initial = "{\"id\":41,\"cmd\":\"echo a\",\"cwd\":\"/tmp\"}\n"
try initial.write(to: storeURL, atomically: true, encoding: .utf8)
incremental.refresh()
let first = incremental.rows[0]
try (initial + "{\"id\":42,\"cmd\":\"echo b\",\"cwd\":\"/tmp\"}\n").write(to: storeURL, atomically: true, encoding: .utf8)
incremental.refresh()
check(incremental.rows[0] === first && incremental.rows[1].canonicalCWD == first.canonicalCWD,
      "Unchanged legacy row or shared canonical path lost during refresh")
try initial.replacingOccurrences(of: "echo a", with: "echo replacement").write(to: storeURL, atomically: true, encoding: .utf8)
incremental.refresh()
check(incremental.rows.count == 1 && incremental.rows[0].cmd == "echo replacement", "Legacy edit or removal missed")
check(resolutions == 1, "Shared clip directory was resolved again during refresh")
print("Three refreshes: unchanged row identity preserved, one canonical lookup, replacement and removal passed")

// A read failure must never become an empty store followed by a rewrite.
try FileManager.default.removeItem(at: storeURL)
try FileManager.default.createDirectory(at: storeURL, withIntermediateDirectories: false)
storeError = nil
ClipEdit.status("failed").persist([1])
check(storeError != nil, "Read failure not surfaced")
var isDirectory: ObjCBool = false
check(FileManager.default.fileExists(atPath: storeURL.path, isDirectory: &isDirectory) && isDirectory.boolValue,
      "Read failure overwrote the store")

// Monthly display IDs, YYMM-N short refs, and picker lookup parity with pick.rs.
let curPeriod = currentPeriod()
let curYYMM = periodYYMM(curPeriod)!
let janRow = ClipRow(["id": 500, "display_id": 1, "period": "2026-01", "cmd": "echo jan", "project": "app"])
let curRow = ClipRow(["id": 600, "display_id": 1, "period": curPeriod, "cmd": "echo cur", "project": "app"])
let legacyRow = ClipRow(["id": 42, "cmd": "echo legacy", "project": "app"])
check(janRow.displayID == 1 && janRow.shortID == "2601-1" && janRow.displayLabel(currentPeriod: curPeriod) == "2601-1",
      "Previous month clip must show compact YYMM-N label")
check(curRow.displayID == 1 && curRow.shortID == "\(curYYMM)-1" && curRow.displayLabel(currentPeriod: curPeriod) == "#1",
      "Current month clip must show clean #display_id with YYMM-N shortID")
check(legacyRow.displayID == 42 && legacyRow.displayLabel(currentPeriod: curPeriod) == "#42",
      "Legacy clip without display_id must fall back to id")
let idSearchModel = PickerModel()
idSearchModel.load([curRow, janRow])
idSearchModel.query = "#1"
check(idSearchModel.items.map(\.id) == [600, 500], "Display ID search must return newest first")
idSearchModel.query = "2601-1"
check(idSearchModel.items.map(\.id) == [500], "Compact YYMM-N search failed")
idSearchModel.query = "\(curYYMM)-1"
check(idSearchModel.items.map(\.id) == [600], "Current month YYMM-N search failed")
idSearchModel.query = "2026-01#1"
check(idSearchModel.items.map(\.id) == [500], "Period-qualified search failed")
idSearchModel.query = "@500"
check(idSearchModel.items.map(\.id) == [500], "Canonical @id search failed")
idSearchModel.query = "600"
check(idSearchModel.items.map(\.id) == [600], "Canonical fallback search failed")
}

let checked = DispatchSemaphore(value: 0)
DispatchQueue.global().async {
    try! checkModelAndDisk()
    checked.signal()
}
checked.wait()

// Exercise the same asynchronous store used by the menu, picker and toast.
try FileManager.default.removeItem(at: storeURL)
try "{\"id\":1,\"cmd\":\"echo snapshot\"}\n".write(to: storeURL, atomically: true, encoding: .utf8)
func pump(_ condition: String, until ready: () -> Bool) {
    let deadline = Date().addingTimeInterval(4)
    while !ready() && Date() < deadline { RunLoop.main.run(until: Date().addingTimeInterval(0.002)) }
    check(ready(), "Timed out waiting for \(condition)")
}
let uiStore = AppStore { _, _ in fatalError("Unexpected copy") }
uiStore.refresh()
pump("initial store snapshot") { uiStore.rows.first?.id == 1 }
let busy = open(lockURL.path, O_WRONLY)
check(flock(busy, LOCK_EX | LOCK_NB) == 0, "Lock test setup")
onStoreError = { _ in }
uiStore.perform(.status("failed"), ids: [1])
check(uiStore.rows.first?.status == "failed", "Optimistic failure missing")
pump("rollback after lock contention") { uiStore.rows.first?.status == "queued" }
flock(busy, LOCK_UN)
close(busy)
uiStore.perform(.archive, ids: [1])
check(uiStore.rows.isEmpty && uiStore.undoIDs == [1], "Optimistic archive missing")
uiStore.undoArchive()
uiStore.perform(.status("failed"), ids: [1])
uiStore.perform(.status("queued"), ids: [1])
uiStore.perform(.status("succeeded"), ids: [1])
uiStore.queue.sync {}
let finalRecord = try JSONSerialization.jsonObject(with: Data(contentsOf: storeURL)) as! Clip
check(clipStatus(finalRecord) == "succeeded" && finalRecord["revision"] as? Int == 1, "Rapid edits reordered")
check((finalRecord["history"] as? [Clip])?.compactMap { $0["action"] as? String } ==
    ["archive", "restore", "failed", "requeue", "succeeded"], "Queued writes lost or duplicated")
print("Optimistic status and archive, rollback under lock, undo and ordered durable writes passed")
var notifications = 0
let watcher = StoreWatcher { notifications += 1 }
pump("watcher registration") { notifications > 0 }
let initialNotifications = notifications
let eventStart = DispatchTime.now().uptimeNanoseconds
try "{\"id\":2}\n".write(to: storeURL, atomically: true, encoding: .utf8)
pump("atomic replacement notification") { notifications > initialNotifications }
let afterRename = notifications
let file = try FileHandle(forWritingTo: storeURL)
try file.seekToEnd()
try file.write(contentsOf: Data("{\"id\":3}\n".utf8))
try file.close()
pump("append notification after rename") { notifications > afterRename }
print("Watcher delivered atomic replacement and append in \(Double(DispatchTime.now().uptimeNanoseconds - eventStart) / 1e6) ms total")
// Replacing the marker directory must not leave us watching its old inode.
let removedWaiters = storeDir.appendingPathComponent("former-waiters")
let beforeMove = notifications
try FileManager.default.moveItem(at: waitersDir, to: removedWaiters)
try FileManager.default.createDirectory(at: waitersDir, withIntermediateDirectories: true)
pump("replacement waiter directory") { notifications > beforeMove }
let beforeMarker = notifications
try "{}".write(to: waitersDir.appendingPathComponent("marker.tmp"), atomically: false, encoding: .utf8)
pump("new marker in replacement directory") { notifications > beforeMarker }
print("Watcher followed a new waiter directory")
// A copy offered before a concurrent CLI replacement must never mark that replacement copied.
let offered = "{\"id\":8,\"cmd\":\"echo offered\",\"cwd\":\"/tmp\",\"revision\":1,\"ephemeral\":true}\n"
try offered.write(to: storeURL, atomically: true, encoding: .utf8)
var payload: String?
let raceStore = AppStore { text, concealed in
    check(concealed, "Ephemeral copy lacked pasteboard hints")
    payload = text
    return true
}
raceStore.refresh()
pump("offered command") { raceStore.row(for: 8) != nil }
let replacement = offered.replacingOccurrences(of: "offered", with: "replacement")
try replacement.write(to: storeURL, atomically: true, encoding: .utf8)
check(raceStore.copy(8, withCD: true, activeDir: "/private/tmp") == "echo offered" && payload == "echo offered",
      "Copy must use the displayed row and cached canonical directory")
pump("concurrent replacement") { raceStore.row(for: 8)?.cmd == "echo replacement" }
check(raceStore.row(for: 8)?.copies == 0 && raceStore.row(for: 8)?.status == "queued", "Stale copy misattributed")
print("Concurrent CLI replacement reconciled without recording a copy against the new command")

// A displayed revision can be superseded on disk or in the app snapshot.
let displayedRow = raceStore.row(for: 8)!
let newer = "{\"id\":8,\"cmd\":\"echo newest\",\"revision\":2}\n"
try newer.write(to: storeURL, atomically: true, encoding: .utf8)
raceStore.perform(.status("succeeded"), ids: [8], reviewed: displayedRow)
pump("newer revision after stale status") { raceStore.row(for: 8)?.revision == 2 }
check(raceStore.row(for: 8)?.status == "queued", "A stale Done completed a replacement")
check(!raceStore.perform(.status("failed"), ids: [8], reviewed: displayedRow), "Stale toast outcome accepted")
check(raceStore.copy(8, reviewed: displayedRow) == nil, "Stale menu copied a replacement")
raceStore.queue.async {
    check(ClipEdit.copy(displayedRow).persist([8]).isEmpty, "Copy edit lost its reviewed row")
}
raceStore.queue.sync {}
check(try String(contentsOf: storeURL, encoding: .utf8) == newer, "Stale status changed replacement on disk")

let expires = Date().timeIntervalSince1970 + 0.5
try "{\"id\":9,\"cmd\":\"echo timed\",\"expires_at\":\(expires)}\n".write(to: storeURL, atomically: true, encoding: .utf8)
raceStore.refresh()
pump("initial expiring row") { raceStore.snapshot.ready == [9] }
pump("TTL expiry without a file write") { raceStore.row(for: 9)?.expired == true }
check(raceStore.snapshot.ready.isEmpty && raceStore.copy(9) == nil, "Expired clip remained ready without a file change")
print("Stale menu and status actions rejected. Expiry refreshed without a file write.")

// Check the transport and the project fixture independently of publication.
let peerChecked = DispatchSemaphore(value: 0)
DispatchQueue.global().async {
    guard let panes = herdrRequest("pane.list")?["panes"] as? [Clip] else {
        fatalError("No pane.list reply from the fake Herdr peer")
    }
    let projects = panes.compactMap { ($0["cwd"] ?? $0["foreground_cwd"]) as? String }
        .map { projectName(forDirectory: $0) }
    check(projects == ["alpha", "alpha", "beta", "empty"], "Unexpected peer projects: \(projects)")
    peerChecked.signal()
}
check(peerChecked.wait(timeout: .now() + 4) == .success, "Timed out checking Herdr pane projects")

// Exercise the production write -> snapshot -> Unix socket path. The fake peer
// acknowledges a unique final token only when both workspaces were reported.
let sidebarRecords = """
{"id":1,"project":"alpha","group":"g","cmd":"first"}
{"id":2,"project":"alpha","group":"g","cmd":"blocked"}
{"id":3,"project":"beta","cmd":"independent","ts":1}
{"id":4,"project":"alpha","archived":true}
{"id":5,"project":"empty","cmd":"archive me"}
"""
try sidebarRecords.write(to: storeURL, atomically: true, encoding: .utf8)
let sidebarStore = AppStore { _, _ in fatalError("Unexpected copy") }
// Clip 3 is outside the active window, but the sidebar must still count it, as the CLI does.
sidebarStore.setActiveWindowDays(7)
pump("sidebar fixture") { sidebarStore.rows.count == 3 && sidebarStore.hiddenOlderCount == 1 }
check(sidebarStore.perform(.archive, ids: [5]), "Sidebar archive rejected")
sidebarStore.queue.sync {}
check(sidebarStore.snapshot.ready == [1, 3], "Incorrect ready set before sidebar publication")
let ack = ProcessInfo.processInfo.environment["AGENT_CLIP_TEST_ACK"]!
pump("two workspace reports from the fake Herdr peer") { FileManager.default.fileExists(atPath: ack) }
print("Unix socket peer verified pane.list, grouped readiness, per-space project deduplication, null token and metadata sequence")

// 7-day active recency window hides stale projects/clips while preserving recent, updated, undated, and waited-on clips.
let nowTS = Date().timeIntervalSince1970
let recentTS = nowTS - 3600
let staleTS = nowTS - 20 * 86_400
let windowWaiter = waitersDir.appendingPathComponent("904.\(ProcessInfo.processInfo.processIdentifier).json")
try FileManager.default.createDirectory(at: waitersDir, withIntermediateDirectories: true)
try "{\"id\":904,\"pid\":\(ProcessInfo.processInfo.processIdentifier),\"agent\":\"claude\",\"deadline_at\":\(nowTS + 60)}"
    .write(to: windowWaiter, atomically: true, encoding: .utf8)
let windowRecords = """
{"id":901,"project":"recent-app","cmd":"echo recent","ts":\(recentTS)}
{"id":902,"project":"touched-app","cmd":"echo touched","ts":\(staleTS),"updated_at":\(recentTS)}
{"id":903,"project":"old-app","cmd":"echo old","ts":\(staleTS)}
{"id":904,"project":"waited-app","cmd":"echo waited","ts":\(staleTS)}
{"id":905,"project":"legacy-app","cmd":"echo legacy"}
"""
try windowRecords.write(to: storeURL, atomically: true, encoding: .utf8)
let windowStore = AppStore { _, _ in true }
windowStore.setActiveWindowDays(7)
pump("7-day window initial load") { windowStore.rows.count == 4 && windowStore.hiddenOlderCount == 1 }
check(Set(windowStore.rows.map(\.id)) == [901, 902, 904, 905], "7-day window filtered wrong rows: \(windowStore.rows.map(\.id))")
let windowPicker = PickerModel()
windowPicker.load(windowStore.rows.reversed(), waiters: windowStore.waiters,
                  groups: windowStore.snapshot.groups,
                  pendingByProject: windowStore.snapshot.pendingByProject,
                  pendingTotal: windowStore.snapshot.pendingTotal)
check(!windowPicker.scopes.contains("old-app"), "Stale project appeared in 7-day picker scopes")
check(windowPicker.scopes.contains("recent-app") && windowPicker.scopes.contains("touched-app") && windowPicker.scopes.contains("waited-app"),
      "Active project missing from 7-day picker scopes")
// Fast copy snapshot path keeps pending counts accurate without full GroupIndex rebuild.
let beforePending = windowStore.snapshot.pendingTotal
check(windowStore.copy(901) == "echo recent", "Copy failed in windowStore")
check(windowStore.snapshot.pendingTotal == beforePending - 1 && windowStore.snapshot.pendingByProject["recent-app"] == nil,
      "Fast copy snapshot update miscalculated pending counts")
windowStore.showOlder(true)
pump("showOlder reveals stale rows") { windowStore.rows.count == 5 && windowStore.hiddenOlderCount == 0 }
windowPicker.load(windowStore.rows.reversed(), waiters: windowStore.waiters)
check(windowPicker.scopes.contains("old-app"), "Stale project missing after showOlder(true)")
try? FileManager.default.removeItem(at: windowWaiter)
windowStore.queue.sync {}
print("7-day active recency window, waiter pinning, older toggle and fast copy snapshot passed")

// Hiding old clips must not change group order, ID lookup or what counts as news.
let oldTS = nowTS - 9 * 86_400
func writeOrder(_ lines: [String]) throws {
    try (lines.joined(separator: "\n") + "\n").write(to: storeURL, atomically: true, encoding: .utf8)
}
let orderLines = [
    "{\"id\":2055,\"display_id\":55,\"project\":\"p\",\"cmd\":\"echo wanted\",\"ts\":\(oldTS)}",
    "{\"id\":2100,\"project\":\"p\",\"cwd\":\"/tmp/p\",\"group\":\"ship\",\"cmd\":\"echo step1\",\"ts\":\(oldTS)}",
    "{\"id\":2101,\"project\":\"p\",\"cwd\":\"/tmp/p\",\"group\":\"ship\",\"cmd\":\"echo step2\",\"ts\":\(recentTS)}",
    "{\"id\":2200,\"project\":\"solo\",\"cmd\":\"echo solo\",\"ts\":\(recentTS)}",
    "{\"id\":2201,\"project\":\"other\",\"cmd\":\"curl localhost:2055\",\"ts\":\(recentTS)}",
]
try writeOrder(orderLines)
let orderStore = AppStore { _, _ in fatalError("A blocked group step reached the clipboard") }
orderStore.setActiveWindowDays(7)
pump("order fixture") { orderStore.hiddenOlderCount == 1 }
check(orderStore.rows.map(\.id) == [2100, 2101, 2200, 2201], "An old step that blocks a recent one must stay visible")
check(orderStore.snapshot.ready == [2055, 2100, 2200, 2201], "Hiding old clips changed readiness: \(orderStore.snapshot.ready)")
check(orderStore.copy(2101) == nil, "Step 2 was copied before step 1")
check(orderStore.snapshot.pendingByProject["p"] == 1, "Hidden clips must not count in the picker tabs")

var arrivals = ToastArrivals()
check(arrivals.update(orderStore.snapshot).count == 4, "Initial arrivals")
let orderPicker = PickerModel()
func loadOrder(without id: Int? = nil) {
    orderPicker.load(orderStore.rows.filter { $0.id != id }.reversed(), hidden: orderStore.snapshot.hidden.reversed())
}
loadOrder()
for query in ["2055", "@2055", "#55", "55"] {
    orderPicker.query = query
    check(orderPicker.items.map(\.id) == [2055], "\(query) found \(orderPicker.items.map(\.id))")
}
orderPicker.previewID = 2055
check(orderPicker.previewRow?.id == 2055, "A clip outside the window has no preview")
orderPicker.previewID = nil
orderPicker.query = "wanted"
check(orderPicker.items.isEmpty, "Text search must respect the active window")
orderPicker.query = ""
orderPicker.scope = "solo"
let tabsBefore = orderPicker.scopes
loadOrder(without: 2200)
check(orderPicker.scope == "solo" && orderPicker.selectedRow == nil && orderPicker.scopes == tabsBefore,
      "Emptying a tab selected a command in another project")
orderPicker.scope = "other"
loadOrder(without: 2200)
check(!orderPicker.scopes.contains("solo"), "An empty tab stayed after leaving it")

orderStore.showOlder(true)
pump("older order rows") { orderStore.rows.count == 5 }
check(arrivals.update(orderStore.snapshot).isEmpty, "Showing older clips announced them as new")
orderStore.showOlder(false)
pump("older order rows hidden again") { orderStore.rows.count == 4 }
check(arrivals.update(orderStore.snapshot).isEmpty, "Hiding older clips announced clips")
var requeued = orderLines
requeued[0] = requeued[0].replacingOccurrences(of: "\"ts\"", with: "\"updated_at\":\(nowTS),\"ts\"")
try writeOrder(requeued)
orderStore.refresh()
pump("re-queued old clip") { orderStore.hiddenOlderCount == 0 }
check(orderStore.rows.contains { $0.id == 2055 } && arrivals.update(orderStore.snapshot) == [2055],
      "A re-queued old clip was not announced")

// A clip crosses the window without any file write, even while the file cannot be read.
try writeOrder(["{\"id\":2300,\"cmd\":\"echo aging\",\"ts\":\(Date().timeIntervalSince1970 - 7 * 86_400 + 1.5)}"])
let agingStore = AppStore { _, _ in true }
var readErrors = 0
agingStore.setActiveWindowDays(7)
pump("aging row") { agingStore.rows.count == 1 }
onStoreError = { _ in DispatchQueue.main.async { readErrors += 1 } }
check(chmod(storeURL.path, 0) == 0, "Unreadable store setup")
try FileManager.default.setAttributes([.modificationDate: Date()], ofItemAtPath: storeURL.path)
pump("aging without a file write") { agingStore.rows.isEmpty && agingStore.hiddenOlderCount == 1 }
let settle = Date().addingTimeInterval(0.3)
while Date() < settle { RunLoop.main.run(until: Date().addingTimeInterval(0.01)) }
check(readErrors < 5, "An unreadable store caused a refresh loop: \(readErrors) errors")
check(chmod(storeURL.path, 0o600) == 0, "Readable store setup")
onStoreError = { _ in }
print("Group order, ID lookup, tabs, arrivals and aging passed with old clips hidden")

// Herdr Desktop App state resolution: focused directory, live terminal, closed-terminal space fallback, and closed space.
let herdrEnvReady = ProcessInfo.processInfo.environment["AGENT_CLIP_HERDR_APP_BIN"] != nil
if herdrEnvReady {
    let herdrChecked = DispatchSemaphore(value: 0)
    DispatchQueue.global().async {
        let state = HerdrDesktopState.load(includeStatus: true)
        check(state.available, "HerdrDesktopState failed to load from fake herdr-app")
        let expectedBeta = realPath(ProcessInfo.processInfo.environment["AGENT_CLIP_TEST_BETA_DIR"]!)
        let expectedGamma = realPath(ProcessInfo.processInfo.environment["AGENT_CLIP_TEST_GAMMA_DIR"]!)
        check(state.focusedDirectory.map(realPath) == expectedBeta,
              "herdrFocusedDirectory returned wrong dir: \(state.focusedDirectory ?? "nil")")
        check(herdrFocusedDirectory().map(realPath) == expectedBeta, "herdrFocusedDirectory helper mismatch")
        let liveRow = ClipRow(["id": 1, "project": "beta", "cwd": expectedBeta, "hc_terminal": "t3", "hc_space": "sp_beta"])
        if case let .liveTerminal(spID, spName, tabID, tabName, paneID, termID, isSub, _, _) = state.resolve(for: liveRow) {
            check(spID == "sp_beta" && spName == "beta" && tabID == "tb_b2" && tabName == "2" && paneID == "p3" && termID == "t3" && !isSub,
                  "Live terminal resolution mismatch")
        } else { fatalError("Expected liveTerminal for t3") }
        let subRow = ClipRow(["id": 2, "project": "beta", "cwd": expectedBeta, "hc_terminal": "t3s"])
        if case let .liveTerminal(spID, _, _, _, _, termID, isSub, _, _) = state.resolve(for: subRow) {
            check(spID == "sp_beta" && termID == "t3s" && isSub, "Sub-agent resolution mismatch")
        } else { fatalError("Expected liveTerminal sub-agent for t3s") }
        let closedSaved = ClipRow(["id": 3, "project": "beta", "cwd": expectedGamma, "hc_terminal": "t_gone", "hc_space": "sp_beta"])
        check(state.resolve(for: closedSaved) == .terminalClosedSpaceOpen(spaceID: "sp_beta", spaceName: "beta"),
              "Closed terminal with saved hc_space did not fall back to open space")
        let closedCore = ClipRow(["id": 4, "project": "beta", "cwd": expectedGamma, "hc_terminal": "t_finished"])
        check(state.resolve(for: closedCore) == .terminalClosedSpaceOpen(spaceID: "sp_beta", spaceName: "beta"),
              "Closed terminal in terminals.json did not fall back to open space")
        let closedCWD = ClipRow(["id": 5, "project": "beta", "cwd": expectedBeta, "hc_terminal": "t_pruned"])
        check(state.resolve(for: closedCWD) == .terminalClosedSpaceOpen(spaceID: "sp_beta", spaceName: "beta"),
              "Pruned terminal did not match open space by live terminal cwd")
        let closedBoth = ClipRow(["id": 6, "project": "gamma", "cwd": expectedGamma, "hc_terminal": "t_gone2", "hc_space": "sp_closed", "hc_space_name": "gamma"])
        check(state.resolve(for: closedBoth) == .terminalAndSpaceClosed(spaceName: "gamma"),
              "Closed terminal and closed space was not marked closed")
        let legacyOpen = ClipRow(["id": 7, "project": "beta", "cwd": expectedBeta])
        check(state.resolve(for: legacyOpen) == .spaceOpen(spaceID: "sp_beta", spaceName: "beta"),
              "Non-Herdr clip with open Herdr space did not resolve spaceOpen")
        check(state.openSpace(forProject: "beta")?.id == "sp_beta", "openSpace(forProject:) failed")

        // A clip's own terminal comes first. An open space is only a fallback for it.
        for own: Clip in [["tty": "/dev/ttys001"], ["herdr_pane": "w1:p4"], ["agent": "codex", "session_id": "unmatched"]] {
            let record = own.merging(["id": 8, "project": "beta", "cwd": expectedBeta]) { a, _ in a }
            check(state.resolve(for: ClipRow(record)) == .none, "Guessed a space over the clip's own terminal: \(own)")
            check(state.openSpace(for: ClipRow(record))?.id == "sp_beta", "Lost the open-space fallback: \(own)")
        }
        // Folders above or below an open space hold other projects.
        for cwd in [(expectedBeta as NSString).deletingLastPathComponent, expectedBeta + "/nested"] {
            let other = ClipRow(["id": 9, "project": "unrelated", "cwd": cwd, "hc_terminal": "t_gone3"])
            check(state.resolve(for: other) == .terminalAndSpaceClosed(spaceName: nil), "Shared folder matched a space: \(cwd)")
        }
        let newer = ClipRow(["id": 10, "project": "gamma", "cwd": expectedGamma, "hc_terminal": "t_new",
                             "ts": state.loadedAt + 5])
        check(state.resolve(for: newer) == .none, "A clip newer than the listing was reported closed")
        let hangStart = Date()
        let hung = runHerdrApp(["hang"])
        check(!hung.ok && Date().timeIntervalSince(hangStart) < 10, "A stuck herdr-app blocked its caller")
        // Clips from another machine only ever resolve to that machine's spaces, even for equal paths and names.
        let remoteLive = ClipRow(["id": 8, "machine": "mini", "project": "beta", "cwd": "/srv/beta", "hc_terminal": "mini/t3"])
        if case let .liveTerminal(spID, _, _, _, paneID, termID, _, _, _) = state.resolve(for: remoteLive) {
            check(spID == "mini/sp_r" && paneID == "mini/p3" && termID == "mini/t3", "Remote terminal resolution mismatch")
        } else { fatalError("Expected liveTerminal for mini/t3") }
        let remoteCodex = ClipRow(["id": 9, "machine": "mini", "project": "beta", "cwd": expectedBeta, "agent": "codex", "session_id": "x"])
        check(remoteCodex.canFocusHerdr && state.resolve(for: remoteCodex) == .spaceOpen(spaceID: "mini/sp_r", spaceName: "beta"),
              "Remote clip without a terminal did not find its machine's space")
        let otherMachine = ClipRow(["id": 10, "machine": "vps", "project": "beta", "cwd": expectedBeta])
        check(state.resolve(for: otherMachine) == .none, "Remote clip resolved to a different machine's space")
        let status = URL(fileURLWithPath: ProcessInfo.processInfo.environment["AGENT_CLIP_TEST_STATUS"]!)
        try! Data(#"{"focused_pane": "mini/p3"}"#.utf8).write(to: status)
        check(herdrFocusedDirectory() == "/srv/beta", "Focused remote terminal did not report its folder")
        herdrChecked.signal()
    }
    check(herdrChecked.wait(timeout: .now() + 20) == .success, "Timed out checking HerdrDesktopState")
    print("HerdrDesktopState focused dir, live terminal, closed-terminal space fallback and closed-space checks passed")
}

// Clips mirrored from another machine: labels, grouping, search and copying.
let remoteStep: Clip = ["id": 41, "display_id": 2, "period": currentPeriod(), "machine": "mini", "cmd": "make", "cwd": "/tmp/repo",
                        "project": "demo", "status": "queued", "group": "setup", "peer": ["id": 2]]
let localStep: Clip = ["id": 40, "display_id": 2, "period": currentPeriod(), "cmd": "make", "cwd": "/tmp/repo",
                       "project": "demo", "status": "queued", "group": "setup"]
let mirrored = ClipRow(remoteStep)
let localRow = ClipRow(localStep, canonicalCWD: "/tmp/repo")
check(mirrored.displayLabel() == "mini#2" && clipDisplayLabel(remoteStep) == "mini#2", "Remote label lost its machine")
check(ClipRow(remoteStep.merging(["period": "2025-01"]) { $1 }).displayLabel() == "mini#2501-2", "Remote month label")
check(mirrored.canonicalCWD == "/tmp/repo", "Remote folder was resolved through local symlinks")
check(groupBlocker(for: mirrored, in: [localRow, mirrored]) == nil, "A local step blocked another machine's group")
var resynced = remoteStep
resynced["peer"] = ["id": 2, "updated_at": 5]
check(mirrored.matchesPresentation(of: ClipRow(resynced)), "Sync bookkeeping caused a redraw")
let remotePicker = PickerModel()
remotePicker.activeDirectory = "/tmp/repo"
remotePicker.load([mirrored, localRow])
check(!remotePicker.isDifferentDirectory(mirrored), "Remote folder was compared with a local one")
remotePicker.query = "mini#2"
check(remotePicker.items.map(\.id) == [41], "Machine reference did not select its clip")
remotePicker.query = "mini"
check(remotePicker.items.map(\.id) == [41], "Machine name is not searchable")
print("Remote clip labels, groups, search and folder checks passed")
print("Swift model and store regression checks passed")
'''


class HerdrPeer(socketserver.StreamRequestHandler):
    def handle(self):
        request = json.loads(self.rfile.readline())
        assert request["id"] == "agent-clip"
        if request["method"] == "pane.list":
            self.server.pane_requests += 1
            panes = [
                {"workspace_id": "active", "cwd": str(self.server.projects / "alpha")},
                {"workspace_id": "active", "cwd": str(self.server.projects / "alpha")},
                {"workspace_id": "active", "foreground_cwd": str(self.server.projects / "beta")},
                {"workspace_id": "empty", "cwd": str(self.server.projects / "empty")},
            ]
            result = {"panes": panes}
        else:
            assert request["method"] == "workspace.report_metadata"
            params = request["params"]
            assert params["source"] == "agent-clip" and params["seq"] > 0
            reports = self.server.reports.setdefault(params["seq"], {})
            reports[params["workspace_id"]] = params["tokens"]["clips"]
            if reports == {"active": "📋 2", "empty": None}:
                self.server.ack.touch()
            result = {}
        self.wfile.write(json.dumps({"result": result, "error": None}).encode() + b"\n")


def main():
    source = (Path(__file__).resolve().parents[1] / "AgentClip.swift").read_text()
    # Include actual production declarations; omit only the application entry point.
    source = source[: source.rindex("let app = NSApplication.shared")]
    with tempfile.TemporaryDirectory(prefix="agent-clip-swift-check-") as temp:
        root = Path(temp)
        harness = root / "main.swift"
        binary = root / "checks"
        harness.write_text(source + CHECKS)
        env = dict(os.environ, AGENT_CLIP_DIR=str(root / "store"), XDG_CONFIG_HOME=str(root / "config"),
                   XDG_STATE_HOME=str(root / "state"), CODEX_HOME=str(root / "codex"))
        env["AGENT_CLIP_CASES"] = str(Path(__file__).resolve().parents[2] / "tests/lifecycle.json")
        beta_dir = root / "herdr-repos" / "beta"
        gamma_dir = root / "herdr-repos" / "gamma"
        for d in (beta_dir, gamma_dir):
            (d / ".git").mkdir(parents=True, exist_ok=True)
            (d / ".git" / "HEAD").write_text("ref: refs/heads/main\n")
        core_path = root / "state" / "herdr-core" / "default" / "terminals.json"
        core_path.parent.mkdir(parents=True, exist_ok=True)
        core_path.write_text(json.dumps({
            "terminals": {
                "1": {"address": "t3", "state": "live", "cwd": str(beta_dir), "last_cwd": str(beta_dir),
                      "labels": {"herdr.space": "sp_beta", "herdr.tab": "tb_b2", "where": "beta / 2"}},
                "2": {"address": "t_finished", "state": "finished", "cwd": str(beta_dir), "last_cwd": str(beta_dir),
                      "labels": {"herdr.space": "sp_beta", "herdr.tab": "tb_old", "where": "beta / 9"}},
            }
        }))
        ls_path = root / "herdr-ls.json"
        ls_path.write_text(json.dumps({
            "spaces": [{
                "id": "sp_beta", "name": "beta", "folder": "/stale/wrong", "machine": None, "active": True,
                "tabs": [{
                    "id": "tb_b2", "name": "2", "active": True,
                    "terminals": [{"terminal": "t3", "pane": "p3", "app": "antigravity", "sub_agents": [{"terminal": "t3s"}]}]
                }]
            }, {
                "id": "mini/sp_r", "name": "beta", "folder": "/srv", "machine": "mini", "active": False,
                "tabs": [{
                    "id": "mini/tb_r", "name": "1", "active": True,
                    "terminals": [{"terminal": "mini/t3", "pane": "mini/p3", "app": "codex", "sub_agents": []}]
                }]
            }]
        }))
        st_path = root / "herdr-status.json"
        st_path.write_text(json.dumps({"space": "sp_beta", "tab": "tb_b2", "focused_pane": "p3", "agent": "t3"}))
        fake_herdr_app = root / "fake-herdr-app"
        fake_herdr_app.write_text(
            f"#!/bin/sh\nif [ \"$1\" = \"ls\" ]; then cat \"{ls_path}\"; exit 0; fi\n"
            f"if [ \"$1\" = \"hang\" ]; then exec sleep 30; fi\n"
            f"if [ \"$1\" = \"status\" ]; then cat \"{st_path}\"; exit 0; fi\n"
            f"echo '{{\"ok\":true}}'\n"
        )
        fake_herdr_app.chmod(0o755)
        env["AGENT_CLIP_HERDR_APP_BIN"] = str(fake_herdr_app)
        env["AGENT_CLIP_HERDR_APP_TIMEOUT"] = "2"
        fake_hc = root / "fake-hc"
        fake_hc.write_text("#!/bin/sh\n[ \"$1 $2\" = 'get mini/t3' ] && echo '{\"cwd\": \"/srv/beta\", \"last_cwd\": null}'\n")
        fake_hc.chmod(0o755)
        env["AGENT_CLIP_HC_BIN"] = str(fake_hc)
        env["AGENT_CLIP_TEST_STATUS"] = str(st_path)
        env["AGENT_CLIP_TEST_BETA_DIR"] = str(beta_dir)
        env["AGENT_CLIP_TEST_GAMMA_DIR"] = str(gamma_dir)
        # Compile before starting the timed event-loop checks. The interpreter can
        # otherwise perform lazy compilation while an expiry or watcher is live.
        subprocess.run(
            ["swiftc", "-module-cache-path", str(root / "module-cache"), str(harness), "-o", str(binary)],
            env=env, check=True,
        )
        # Darwin limits sockaddr_un paths to 103 bytes; some users have long TMPDIRs.
        with tempfile.TemporaryDirectory(dir="/tmp", prefix="ac-rpc-") as socket_dir:
            sock = str(Path(socket_dir) / "peer.sock")
            env["HERDR_SOCKET_PATH"] = sock
            with socketserver.UnixStreamServer(sock, HerdrPeer) as peer:
                # Do not depend on the path, contents or Git parents of /tmp.
                peer.projects = root / "workspaces"
                for name in ("alpha", "beta", "empty"):
                    git = peer.projects / name / ".git"
                    git.mkdir(parents=True)
                    (git / "HEAD").write_text("ref: refs/heads/main\n")
                peer.pane_requests = 0
                peer.reports = {}
                peer.ack = root / "sidebar-ok"
                env["AGENT_CLIP_TEST_ACK"] = str(peer.ack)
                thread = threading.Thread(target=peer.serve_forever, daemon=True)
                thread.start()
                try:
                    subprocess.run([binary], env=env, check=True, timeout=90)
                finally:
                    peer.shutdown()
                    thread.join()
                    print(f"Fake Herdr peer received {peer.pane_requests} pane requests and reports {peer.reports}")


if __name__ == "__main__":
    main()
