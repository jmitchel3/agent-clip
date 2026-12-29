// Agent Clip: menu bar list of commands AI agents queued via `agent-clip add`.
// Click the icon (or ⌘⇧C) for the picker; right-click for settings. ⌃⌥C copies the newest command,
// and a toast appears whenever an agent queues something. Shares ~/.agent-clip/clips.jsonl
// (and its flock) with the agent-clip CLI.

import AppKit
import Darwin
import Carbon.HIToolbox
import SwiftUI

let storeDir: URL = {
    if let d = ProcessInfo.processInfo.environment["AGENT_CLIP_DIR"] { return URL(fileURLWithPath: d) }
    return FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent(".agent-clip")
}()
let storeURL = storeDir.appendingPathComponent("clips.jsonl")
let lockURL = storeDir.appendingPathComponent(".lock")
let waitersDir = storeDir.appendingPathComponent("waiters")
let menuLimit = 30
let defaultActiveWindowDays = 7
let activeWindowOptions = [7, 14, 30, 0]
let allProjects = "__all__"
let autoProject = "__auto__"
let shellNames: Set<String> = ["zsh", "-zsh", "bash", "-bash", "fish", "-fish", "sh", "-sh"]

typealias Clip = [String: Any]

struct StoreError: LocalizedError {
    let message: String
    var errorDescription: String? { message }
}

var onStoreError: ((String) -> Void)?

func reportStoreError(_ error: Error) {
    onStoreError?(error.localizedDescription)
}

func withLock<T>(_ body: () throws -> T) throws -> T {
    precondition(!Thread.isMainThread)
    try FileManager.default.createDirectory(at: storeDir, withIntermediateDirectories: true,
                                            attributes: [.posixPermissions: 0o700])
    let fd = open(lockURL.path, O_CREAT | O_WRONLY, 0o600)
    guard fd >= 0 else { throw StoreError(message: "Cannot open the clip store lock: \(String(cString: strerror(errno)))") }
    defer { flock(fd, LOCK_UN); close(fd) }
    // Retry briefly for ~3 ms CLI writers without freezing the menu bar if the lock is held.
    var locked = false
    for attempt in 0..<15 {
        if flock(fd, LOCK_EX | LOCK_NB) == 0 {
            locked = true
            break
        }
        if errno != EWOULDBLOCK && errno != EINTR { break }
        if attempt < 14 { usleep(10_000) }
    }
    guard locked else {
        throw StoreError(message: "The clip store is busy. Try the action again.")
    }
    return try body()
}

/// One line of clips.jsonl. Lines that don't parse are written back verbatim, never dropped.
struct StoreLine {
    var raw: String
    var clip: Clip?
}

/// `match` limits JSON parsing to lines that could be relevant; the rest stay raw.
func loadLines(parsing match: (String) -> Bool = { _ in true }) throws -> [StoreLine] {
    precondition(!Thread.isMainThread)
    let data: Data
    do { data = try Data(contentsOf: storeURL) }
    catch let error as NSError where error.domain == NSCocoaErrorDomain && error.code == NSFileReadNoSuchFileError { return [] }
    return data.split(separator: UInt8(ascii: "\n")).compactMap { slice in
        let raw = String(decoding: slice, as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
        guard !raw.isEmpty else { return nil }
        let clip = match(raw) ? (try? JSONSerialization.jsonObject(with: Data(raw.utf8))) as? Clip : nil
        return StoreLine(raw: raw, clip: clip)
    }
}

func saveLines(_ lines: [StoreLine]) throws {
    precondition(!Thread.isMainThread)
    var text = ""
    text.reserveCapacity(lines.reduce(0) { $0 + $1.raw.utf8.count + 1 })
    for l in lines { text += l.raw; text += "\n" }
    let tmp = storeDir.appendingPathComponent("clips.\(ProcessInfo.processInfo.processIdentifier).tmp")
    let fd = open(tmp.path, O_CREAT | O_TRUNC | O_WRONLY, 0o600)
    guard fd >= 0 else {
        throw StoreError(message: "Cannot save the clip store: \(String(cString: strerror(errno)))")
    }
    let writeOK: Bool = text.utf8.withContiguousStorageIfAvailable { buf -> Bool in
        var written = 0
        while written < buf.count {
            let n = Darwin.write(fd, buf.baseAddress!.advanced(by: written), buf.count - written)
            if n < 0 {
                if errno == EINTR { continue }
                return false
            }
            written += n
        }
        return true
    } ?? {
        let bytes = Array(text.utf8)
        return bytes.withUnsafeBufferPointer { buf -> Bool in
            var written = 0
            while written < buf.count {
                let n = Darwin.write(fd, buf.baseAddress!.advanced(by: written), buf.count - written)
                if n < 0 {
                    if errno == EINTR { continue }
                    return false
                }
                written += n
            }
            return true
        }
    }()
    let syncOK = writeOK && fsync(fd) == 0
    close(fd)
    guard syncOK else {
        unlink(tmp.path)
        throw StoreError(message: "Cannot save the clip store: \(String(cString: strerror(errno)))")
    }
    guard rename(tmp.path, storeURL.path) == 0 else {
        unlink(tmp.path)
        throw StoreError(message: "Cannot save the clip store: \(String(cString: strerror(errno)))")
    }
}

let cliURL = FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent(".local/bin/agent-clip")

/// The agent-clip CLI with output discarded, or nil if it isn't installed.
func cliProcess(_ args: [String]) -> Process? {
    precondition(!Thread.isMainThread)
    guard FileManager.default.isExecutableFile(atPath: cliURL.path) else { return nil }
    let p = Process()
    p.executableURL = cliURL
    p.arguments = args
    p.standardOutput = FileHandle.nullDevice
    p.standardError = FileHandle.nullDevice
    return p
}

/// Load, mutate the clips with these ids, and save, all under the shared lock. Only lines that
/// mention one of the ids (or active clips when `validate` needs group context) are parsed.
@discardableResult
func mutate(ids: Set<Int>, validate: (([StoreLine]) throws -> Void)? = nil,
            _ body: (inout Clip) throws -> Bool) -> [Clip] {
    do {
        let changed: [Clip] = try withLock {
            let needles = ids.count <= 32 ? ids.map(String.init) : nil
            var lines = try loadLines { raw in
                if validate != nil { return true }
                return needles?.contains { raw.contains($0) } ?? true
            }
            try validate?(lines)
            var found: Set<Int> = []
            var changed: [Clip] = []
            for i in lines.indices {
                guard var c = lines[i].clip, ids.contains(clipID(c)) else { continue }
                found.insert(clipID(c))
                guard try body(&c) else { continue }
                let d = try JSONSerialization.data(withJSONObject: c, options: [.withoutEscapingSlashes])
                guard let raw = String(data: d, encoding: .utf8) else { throw StoreError(message: "Cannot encode clip #\(clipID(c)).") }
                lines[i] = StoreLine(raw: raw, clip: c)
                changed.append(c)
            }
            guard found == ids else { throw StoreError(message: "A selected clip is no longer available.") }
            if !changed.isEmpty { try saveLines(lines) }
            return changed
        }
        return changed
    } catch { reportStoreError(error); return [] }
}

func clipID(_ c: Clip) -> Int { (c["id"] as? NSNumber)?.intValue ?? -1 }
func copyCount(_ c: Clip) -> Int { (c["copies"] as? [Any])?.count ?? 0 }

func localYearMonth(_ ts: Double) -> String {
    var t = time_t(ts)
    var tmVal = tm()
    localtime_r(&t, &tmVal)
    return String(format: "%04d-%02d", Int(tmVal.tm_year) + 1900, Int(tmVal.tm_mon) + 1)
}

func currentPeriod() -> String {
    localYearMonth(Date().timeIntervalSince1970)
}

func clipDisplayID(_ c: Clip) -> Int {
    (c["display_id"] as? NSNumber)?.intValue ?? clipID(c)
}

func clipPeriod(_ c: Clip) -> String? {
    if let p = c["period"] as? String, !p.isEmpty { return p }
    if let ts = (c["ts"] as? NSNumber)?.doubleValue, ts > 0 { return localYearMonth(ts) }
    return nil
}

func periodYYMM(_ period: String) -> String? {
    let bytes = Array(period.utf8)
    guard bytes.count == 7, bytes[4] == 0x2D,
          bytes[0..<4].allSatisfy({ $0 >= 0x30 && $0 <= 0x39 }),
          bytes[5..<7].allSatisfy({ $0 >= 0x30 && $0 <= 0x39 }) else { return nil }
    let start = period.index(period.startIndex, offsetBy: 2)
    let mid = period.index(period.startIndex, offsetBy: 4)
    let mStart = period.index(period.startIndex, offsetBy: 5)
    return String(period[start..<mid]) + String(period[mStart...])
}

func formatShortID(displayID: Int, period: String?) -> String? {
    guard let period, let yymm = periodYYMM(period) else { return nil }
    return "\(yymm)-\(displayID)"
}

func parsePeriodPrefix(_ s: String) -> String? {
    let bytes = Array(s.utf8)
    if bytes.count == 4, bytes.allSatisfy({ $0 >= 0x30 && $0 <= 0x39 }) {
        let yy = String(s.prefix(2))
        let mm = String(s.suffix(2))
        if let m = Int(mm), (1...12).contains(m) { return "20\(yy)-\(mm)" }
        return nil
    }
    if bytes.count == 7, bytes[4] == 0x2D,
       bytes[0..<4].allSatisfy({ $0 >= 0x30 && $0 <= 0x39 }),
       bytes[5..<7].allSatisfy({ $0 >= 0x30 && $0 <= 0x39 }),
       let m = Int(s.suffix(2)), (1...12).contains(m) {
        return s
    }
    return nil
}

func formatClipLabel(displayID: Int, period: String?, currentPeriod cur: String = currentPeriod()) -> String {
    if let p = period, !p.isEmpty, p != cur {
        return formatShortID(displayID: displayID, period: p) ?? "#\(displayID) · \(p)"
    }
    return "#\(displayID)"
}

/// The machine that owns a clip mirrored by `agent-clip remote`, or nil for clips queued here.
func clipMachine(_ c: Clip) -> String? {
    (c["machine"] as? String).flatMap { $0.isEmpty ? nil : $0 }
}

/// The key in `agent-clip://copy/KEY`. Links name a clip and never carry command text.
func clipKey(from url: URL) -> String? {
    guard url.scheme?.lowercased() == "agent-clip", url.host?.lowercased() == "copy" else { return nil }
    let key = String(url.path.dropFirst())
    return !key.isEmpty && key.utf8.allSatisfy { (48...57).contains($0) || (97...102).contains($0) } ? key : nil
}

/// `mini#55` for a clip that belongs to another machine.
func machineLabel(_ machine: String?, _ label: String) -> String {
    guard let machine else { return label }
    return label.hasPrefix("#") ? machine + label : "\(machine)#\(label)"
}

func clipDisplayLabel(_ c: Clip, currentPeriod cur: String = currentPeriod()) -> String {
    machineLabel(clipMachine(c), formatClipLabel(displayID: clipDisplayID(c), period: clipPeriod(c), currentPeriod: cur))
}

func clipStatus(_ c: Clip) -> String {
    if let state = c["status"] as? String,
       ["queued", "copied", "inserted", "succeeded", "failed"].contains(state) { return state }
    return copyCount(c) > 0 ? "copied" : "queued"
}

func recordEvent(_ c: inout Clip, action: String, from: String? = nil, details: Clip = [:]) {
    var event = details
    event["ts"] = Date().timeIntervalSince1970
    event["action"] = action
    if let from { event["from"] = from; event["to"] = clipStatus(c) }
    let history = (c["history"] as? [Any]) ?? c["history"].map { [$0] } ?? []
    c["history"] = history + [event]
    c["updated_at"] = Date().timeIntervalSince1970
}

func clipActivityTS(_ c: Clip) -> Double {
    let ts = (c["ts"] as? NSNumber)?.doubleValue ?? 0
    let updated = (c["updated_at"] as? NSNumber)?.doubleValue ?? 0
    return max(ts, updated)
}

/// Reuse a row only for byte-identical JSON, including legacy records without revision metadata.
final class ClipStore {
    private let resolvePath: (String) -> String
    init(resolvePath: @escaping (String) -> String = realPath) { self.resolvePath = resolvePath }

    private(set) var rows: [ClipRow] = []
    private(set) var allRows: [ClipRow] = []
    private var stamp: [Int]?
    private var includedArchived = false
    private var archivedLines: Set<Data> = []
    private var cache: [Data: ClipRow] = [:]
    private var paths: [String: String] = [:]
    private(set) var nextExpiry = Double.infinity

    @discardableResult
    func refresh(includeArchived: Bool = false) -> Bool {
        precondition(!Thread.isMainThread)
        var st = stat()
        let now = stat(storeURL.path, &st) == 0
            ? [Int(st.st_ino), Int(st.st_size), st.st_mtimespec.tv_sec, st.st_mtimespec.tv_nsec] : []
        let time = Date().timeIntervalSince1970
        guard now != stamp || includeArchived != includedArchived || time >= nextExpiry else { return false }
        let data: Data
        do { data = try Data(contentsOf: storeURL) }
        catch let e as NSError where e.domain == NSCocoaErrorDomain && e.code == NSFileReadNoSuchFileError { data = Data() }
        catch { reportStoreError(error); return false }
        var live: [Data: ClipRow] = [:]
        var ordered: [ClipRow] = []
        var archived: Set<Data> = []
        var usedPaths: [String: String] = [:]
        var expiry = Double.infinity
        for bytes in data.split(separator: UInt8(ascii: "\n")) {
            if !includeArchived && archivedLines.contains(bytes) { archived.insert(bytes); continue }
            let row: ClipRow
            if let hit = cache[bytes], hit.expiration > time || hit.expired {
                row = hit
            } else {
                guard let c = (try? JSONSerialization.jsonObject(with: bytes)) as? Clip,
                      clipID(c) >= 0 else { continue }
                if !includeArchived && c["archived"] as? Bool == true { archived.insert(bytes); continue }
                let cwd = c["cwd"] as? String ?? ""
                // Another machine's folder must not be resolved through this one's symlinks.
                let canonical = clipMachine(c) != nil ? cwd : usedPaths[cwd] ?? paths[cwd] ?? resolvePath(cwd)
                row = ClipRow(c, canonicalCWD: canonical, now: time)
            }
            if row.archived {
                archived.insert(bytes)
                if !includeArchived { continue }
            }
            if row.machine == nil { usedPaths[row.cwd ?? ""] = row.canonicalCWD }
            if !row.expired { expiry = min(expiry, row.expiration) }
            live[bytes] = row
            ordered.append(row)
        }
        archivedLines = archived
        paths = usedPaths
        cache = live
        stamp = now
        nextExpiry = expiry
        includedArchived = includeArchived
        allRows = ordered
        rows = ordered.filter { !$0.archived }
        return true
    }

}

/// Clips outside the active window, and when the next visible one leaves it. This only affects
/// what is displayed: ordering, lookup and counts always use every unarchived clip.
func olderClips(_ rows: [ClipRow], days: Int, pinned: Set<Int>, now: Double) -> (ids: Set<Int>, next: Double) {
    guard days > 0 else { return ([], .infinity) }
    var ids: Set<Int> = []
    var next = Double.infinity
    for row in rows where row.activityTS > 0 && !pinned.contains(row.id) {
        let deadline = row.activityTS + Double(days) * 86_400
        if deadline <= now { ids.insert(row.id) } else { next = min(next, deadline) }
    }
    guard !ids.isEmpty else { return (ids, next) }
    // Keep an old step visible while it is what a recent step is waiting for.
    let groups = GroupIndex(rows)
    let blockers = rows.filter { $0.group != nil && $0.pending && !ids.contains($0.id) }
        .compactMap { groups.blocker(for: $0)?.id }
    return (ids.subtracting(blockers), next)
}

/// Watches the store directory (atomic renames), waiters directory, and the file itself (appends)
/// with kqueue, so the app sleeps until something writes instead of polling.
final class StoreWatcher {
    private let queue = DispatchQueue(label: "agent-clip.watcher")
    private typealias Watch = (source: DispatchSourceFileSystemObject, inode: UInt64)
    private var dirSource: Watch?
    private var waitersSource: Watch?
    private var fileSource: Watch?
    private var scheduled = false
    private let onChange: () -> Void

    init(onChange: @escaping () -> Void) {
        self.onChange = onChange
        queue.async { self.start() }
    }

    private func start() {
        precondition(!Thread.isMainThread)
        try? FileManager.default.createDirectory(at: storeDir, withIntermediateDirectories: true,
                                                 attributes: [.posixPermissions: 0o700])
        dirSource = watch(storeDir, [.write])
        updateWatches()
        DispatchQueue.main.async(execute: onChange)
    }

    private func watch(_ url: URL, _ mask: DispatchSource.FileSystemEvent) -> Watch? {
        let fd = open(url.path, O_EVTONLY | O_CLOEXEC)
        guard fd >= 0 else { return nil }
        var st = stat()
        guard fstat(fd, &st) == 0 else { close(fd); return nil }
        let source = DispatchSource.makeFileSystemObjectSource(fileDescriptor: fd, eventMask: mask, queue: queue)
        source.setEventHandler { [weak self] in self?.changed() }
        source.setCancelHandler { close(fd) }
        source.resume()
        return (source, st.st_ino)
    }

    // The name may be replaced while we register the watch. Remember the
    // inode of the descriptor we actually opened, and re-arm on a mismatch.
    private func refreshed(_ current: Watch?, at url: URL, mask: DispatchSource.FileSystemEvent) -> Watch? {
        var st = stat()
        guard stat(url.path, &st) == 0 else {
            current?.source.cancel()
            return nil
        }
        if current?.inode == st.st_ino { return current }
        current?.source.cancel()
        return watch(url, mask)
    }

    private func updateWatches() {
        waitersSource = refreshed(waitersSource, at: waitersDir, mask: [.write, .delete, .rename])
        fileSource = refreshed(fileSource, at: storeURL, mask: [.write, .extend, .delete, .rename])
    }

    private func changed() {
        dispatchPrecondition(condition: .onQueue(queue))
        guard !scheduled else { return }
        scheduled = true
        // Coalesce the burst of events one write produces within one queue turn.
        queue.async { [weak self] in
            self?.scheduled = false
            self?.updateWatches()
            if let self { DispatchQueue.main.async(execute: self.onChange) }
        }
    }
}

struct WaiterInfo: Equatable {
    let id: Int
    let pid: pid_t
    let agent: String
    let deadlineAt: Double

    var label: String {
        let left = Int(exactly: max(0, deadlineAt - Date().timeIntervalSince1970).rounded(.up)) ?? 0
        let who = agent.isEmpty || agent == "unknown" ? "Agent" : agent
        return left > 0 ? "\(who) waiting · \(left)s" : "\(who) waiting"
    }
}

func loadActiveWaiters() -> [Int: WaiterInfo] {
    precondition(!Thread.isMainThread)
    var out: [Int: WaiterInfo] = [:]
    guard let files = try? FileManager.default.contentsOfDirectory(at: waitersDir, includingPropertiesForKeys: nil) else {
        return out
    }
    let now = Date().timeIntervalSince1970
    for url in files where url.pathExtension == "json" {
        guard let data = try? Data(contentsOf: url),
              let obj = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any],
              let id = (obj["id"] as? NSNumber)?.intValue,
              let pidNum = (obj["pid"] as? NSNumber)?.int32Value else {
            try? FileManager.default.removeItem(at: url)
            continue
        }
        let pid = pid_t(pidNum)
        let deadline = (obj["deadline_at"] as? NSNumber)?.doubleValue ?? 0
        let alive = pid > 1 && (kill(pid, 0) == 0 || errno == EPERM)
        if !alive || (deadline > 0 && now >= deadline) {
            try? FileManager.default.removeItem(at: url)
            continue
        }
        let agent = (obj["agent"] as? String) ?? "agent"
        let info = WaiterInfo(id: id, pid: pid, agent: agent, deadlineAt: deadline)
        if let existing = out[id] {
            if info.deadlineAt < existing.deadlineAt { out[id] = info }
        } else {
            out[id] = info
        }
    }
    return out
}

enum RiskLevel: Int, Comparable {
    case none = 0, caution = 1, danger = 2
    static func < (lhs: RiskLevel, rhs: RiskLevel) -> Bool { lhs.rawValue < rhs.rawValue }
}

struct SafetyReport {
    let risk: RiskLevel
    let reason: String?
    let sensitive: Bool
    let controlChars: Bool
}

func analyzeCommand(_ cmd: String) -> SafetyReport {
    let lower = cmd.lowercased()
    var risk = RiskLevel.none
    var reasons: [String] = []
    func flag(_ level: RiskLevel, _ reason: String) {
        if level > risk { risk = level }
        if !reasons.contains(reason) { reasons.append(reason) }
    }

    // Destructive patterns
    for seg in lower.components(separatedBy: CharacterSet(charactersIn: "\n;&|")) {
        let toks = seg.split(whereSeparator: \.isWhitespace).map(String.init)
        for (i, tok) in toks.enumerated() where tok == "rm" {
            var hasR = false, hasF = false
            for arg in toks[(i + 1)...] {
                if !arg.hasPrefix("-") || arg == "--" { break }
                if arg == "--recursive" { hasR = true }
                else if arg == "--force" { hasF = true }
                else if !arg.hasPrefix("--") {
                    if arg.contains("r") { hasR = true }
                    if arg.contains("f") { hasF = true }
                }
            }
            if hasR && hasF { flag(.danger, "rm -rf") }
        }
        if toks.contains("git") && toks.contains("push")
            && toks.contains(where: { $0 == "--force" || $0 == "-f" || $0 == "--force-with-lease" }) {
            flag(.danger, "git force push")
        }
    }
    if lower.contains("git reset --hard") { flag(.danger, "git reset --hard") }
    if lower.contains("git clean") && (lower.contains(" -f") || lower.contains(" --force")) { flag(.danger, "git clean -f") }
    if lower.contains("drop table") || lower.contains("drop database") || lower.contains("truncate table") { flag(.danger, "destructive SQL") }
    if lower.contains("kubectl delete") { flag(.danger, "kubectl delete") }
    if lower.contains("terraform destroy") { flag(.danger, "terraform destroy") }
    if lower.contains("dd if=") || lower.contains("mkfs.") || lower.contains("mkfs ") { flag(.danger, "raw disk write") }
    if lower.contains("chmod") && lower.contains("777") { flag(.danger, "chmod 777") }
    if cmd.contains(":(){") { flag(.danger, "fork bomb") }

    // Caution patterns
    let words = lower.components(separatedBy: CharacterSet.alphanumerics.union(CharacterSet(charactersIn: "_-/")).inverted)
    if words.contains("sudo") { flag(.caution, "sudo") }
    if words.contains("eval") { flag(.caution, "eval") }
    if lower.contains("chown -r") || lower.contains("chown -rf") { flag(.caution, "recursive chown") }
    for line in lower.components(separatedBy: "\n") {
        let pipes = line.components(separatedBy: "|")
        if pipes.count >= 2 && (pipes[0].contains("curl") || pipes[0].contains("wget")) {
            for p in pipes.dropFirst() {
                if let first = p.split(whereSeparator: \.isWhitespace).map(String.init).first(where: { $0 != "sudo" && $0 != "env" }),
                   ["sh", "bash", "zsh", "/bin/sh", "/bin/bash", "/bin/zsh"].contains(first) {
                    flag(.caution, "pipe to shell")
                }
            }
        }
    }

    // Secret detection
    let prefixes = ["ghp_", "gho_", "ghu_", "ghs_", "github_pat_", "sk-ant-", "sk-proj-", "sk_live_",
                    "xoxb-", "xoxp-", "xoxp_", "AKIA", "ASIA", "glpat-", "npm_", "pypi-", "AIza"]
    var sensitive = prefixes.contains { cmd.contains($0) }
        || (cmd.contains("-----BEGIN ") && cmd.contains("PRIVATE KEY-----"))
    if !sensitive && (lower.contains("://") || lower.contains("authorization:") || lower.contains("sk-")) {
        sensitive = lower.split(whereSeparator: \.isWhitespace).contains { word in
            if let scheme = word.range(of: "://") {
                let host = word[scheme.upperBound...].prefix { !"/?#".contains($0) }
                if host.contains("@") && host.contains(":") { return true }
            }
            if let start = word.range(of: "sk-"),
               word[..<start.lowerBound].last.map({ !$0.isLetter && !$0.isNumber }) ?? true {
                return word[start.upperBound...].prefix { $0.isLetter || $0.isNumber || "_-".contains($0) }.count >= 16
            }
            return false
        } || lower.contains("authorization: basic ")
    }
    if !sensitive && lower.contains("bearer ") {
        // Never use indices from a lowercased string to slice the original.
        var remainder = lower[...]
        while let range = remainder.range(of: "bearer ") {
            remainder = remainder[range.upperBound...]
            let token = remainder.drop(while: \.isWhitespace).prefix {
                $0.isASCII && ($0.isLetter || $0.isNumber || "._-+/=".contains($0))
            }
            if token.count >= 16 {
                sensitive = true
                break
            }
        }
    }
    if !sensitive {
        for tok in cmd.split(whereSeparator: \.isWhitespace) {
            if let eq = tok.firstIndex(of: "=") {
                let k = tok[..<eq].uppercased()
                let v = tok[tok.index(after: eq)...].trimmingCharacters(in: CharacterSet(charactersIn: "'\",;"))
                if v.count >= 6 && !v.hasPrefix("$"),
                   ["PASSWORD", "PASSWD", "SECRET", "API_KEY", "APIKEY", "ACCESS_TOKEN", "AUTH_TOKEN", "PRIVATE_KEY"].contains(where: { k.contains($0) }) {
                    sensitive = true
                    break
                }
            }
        }
    }

    // Control / Trojan-Source bidi chars
    let controlChars = cmd.unicodeScalars.contains(where: hiddenControl)
    if controlChars { flag(.caution, "control or bidi chars") }

    return SafetyReport(risk: risk, reason: reasons.isEmpty ? nil : reasons.joined(separator: ", "),
                        sensitive: sensitive, controlChars: controlChars)
}

private func hiddenControl(_ scalar: Unicode.Scalar) -> Bool {
    switch scalar.value {
    case 0x09, 0x0A: return false
    case 0...0x1F, 0x7F...0x9F, 0x061C, 0x200B...0x200F, 0x2028...0x202E, 0x2060, 0x2066...0x2069, 0xFEFF:
        return true
    default: return false
    }
}

/// Escapes invisible control and bidi characters so pasted scripts cannot disguise text in the UI.
func displayCommand(_ cmd: String) -> String {
    var out = ""
    out.reserveCapacity(cmd.count)
    for s in cmd.unicodeScalars {
        let v = s.value
        if v == 0x0D { out += "\\r" }
        else if v == 0x1B { out += "\\e" }
        else if hiddenControl(s) {
            out += String(format: "\\u{%04X}", v)
        } else {
            out.unicodeScalars.append(s)
        }
    }
    return out
}

func realPath(_ path: String) -> String {
    precondition(!Thread.isMainThread)
    guard !path.isEmpty else { return "" }
    if let r = realpath(path, nil) {
        defer { free(r) }
        return String(cString: r)
    }
    return URL(fileURLWithPath: path).standardizedFileURL.path
}

/// What `git rev-parse --git-common-dir` prints, read straight from .git (no git process).
func gitCommonDir(from dir: String) -> String? {
    precondition(!Thread.isMainThread)
    let fm = FileManager.default
    var url = URL(fileURLWithPath: dir)
    while true {
        let dotgit = url.appendingPathComponent(".git")
        var isDir: ObjCBool = false
        if fm.fileExists(atPath: dotgit.path, isDirectory: &isDir) {
            if isDir.boolValue {
                if fm.fileExists(atPath: dotgit.appendingPathComponent("HEAD").path) { return dotgit.path }
            } else if let text = try? String(contentsOf: dotgit, encoding: .utf8), text.hasPrefix("gitdir:") {
                let path = text.dropFirst(7).trimmingCharacters(in: .whitespacesAndNewlines)
                let gitdir = path.hasPrefix("/") ? URL(fileURLWithPath: path) : url.appendingPathComponent(path)
                if fm.fileExists(atPath: gitdir.appendingPathComponent("HEAD").path) {
                    guard let common = try? String(contentsOf: gitdir.appendingPathComponent("commondir"), encoding: .utf8)
                    else { return gitdir.path }
                    let c = common.trimmingCharacters(in: .newlines)
                    return c.hasPrefix("/") ? c : gitdir.appendingPathComponent(c).path
                }
            }
        }
        let parent = url.deletingLastPathComponent()
        if parent.path == url.path { return nil }
        url = parent
    }
}

/// Same rule as the CLI: git repo name (worktrees, bare worktrees, and submodules handled),
/// else the folder name.
func projectName(forDirectory dir: String) -> String {
    guard let common = gitCommonDir(from: dir) else { return URL(fileURLWithPath: dir).lastPathComponent }
    let url = URL(fileURLWithPath: realPath(common))
    let name = url.lastPathComponent
    if name == ".git" { return url.deletingLastPathComponent().lastPathComponent }
    if name.hasSuffix(".git"), name.count > 4 { return String(name.dropLast(4)) }
    return name
}

func shellQuote(_ s: String) -> String {
    if s.isEmpty { return "''" }
    let safe = CharacterSet(charactersIn: "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_@%+=:,./-")
    if s.unicodeScalars.allSatisfy({ safe.contains($0) }) { return s }
    return "'" + s.replacingOccurrences(of: "'", with: "'\"'\"'") + "'"
}

func wrapWithCD(_ cmd: String, clipCwd: String?, activeDir: String?) -> String {
    guard let clipCwd, !clipCwd.isEmpty else { return cmd }
    if clipCwd == activeDir { return cmd }
    if cmd.rangeOfCharacter(from: CharacterSet(charactersIn: "\n;&|")) != nil {
        return "cd \(shellQuote(clipCwd)) && {\n\(cmd)\n}"
    }
    return "cd \(shellQuote(clipCwd)) && \(cmd)"
}

/// One newline-framed RPC per local connection. Herdr versions that close after a
/// reply and those that keep connections open both support this exchange.
func herdrRequest(_ method: String, _ params: Clip = [:]) -> Clip? {
    dispatchPrecondition(condition: .notOnQueue(.main))
    let env = ProcessInfo.processInfo.environment
    let config = env["XDG_CONFIG_HOME"].map { URL(fileURLWithPath: $0) }
        ?? FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent(".config")
    let path = env["HERDR_SOCKET_PATH"].flatMap { $0.isEmpty ? nil : $0 } ?? config.appendingPathComponent("herdr/herdr.sock").path
    var addr = sockaddr_un()
    guard !path.utf8.contains(0), path.utf8.count < MemoryLayout.size(ofValue: addr.sun_path) else { return nil }
    addr.sun_family = sa_family_t(AF_UNIX)
    addr.sun_len = UInt8(MemoryLayout<sockaddr_un>.size)
    withUnsafeMutableBytes(of: &addr.sun_path) { $0.copyBytes(from: path.utf8) }

    let fd = socket(AF_UNIX, SOCK_STREAM, 0)
    guard fd >= 0 else { return nil }
    defer { close(fd) }
    var timeout = timeval(tv_sec: 0, tv_usec: 250_000)
    var one: Int32 = 1
    guard setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, socklen_t(MemoryLayout.size(ofValue: one))) == 0,
          setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, socklen_t(MemoryLayout.size(ofValue: timeout))) == 0,
          setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &timeout, socklen_t(MemoryLayout.size(ofValue: timeout))) == 0
    else { return nil }
    let connected = withUnsafePointer(to: &addr) {
        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { Darwin.connect(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size)) }
    }
    guard connected == 0,
          var message = try? JSONSerialization.data(withJSONObject: ["id": "agent-clip", "method": method, "params": params])
    else { return nil }
    message.append(10)
    let sent = message.withUnsafeBytes { bytes -> Bool in
        var offset = 0
        while offset < bytes.count {
            let n = Darwin.write(fd, bytes.baseAddress!.advanced(by: offset), bytes.count - offset)
            if n < 0 && errno == EINTR { continue }
            guard n > 0 else { return false }
            offset += n
        }
        return true
    }
    guard sent else { return nil }
    var data = Data()
    var buf = [UInt8](repeating: 0, count: 4096)
    while data.count < 8 * 1024 * 1024 {
        let n = Darwin.read(fd, &buf, buf.count)
        if n < 0 && errno == EINTR { continue }
        guard n > 0 else { return nil }
        if let end = buf[..<n].firstIndex(of: 10) {
            data.append(buf, count: end)
            guard let reply = (try? JSONSerialization.jsonObject(with: data)) as? Clip,
                  reply["error"] == nil || reply["error"] is NSNull else { return nil }
            return reply["result"] as? Clip ?? [:]
        }
        data.append(buf, count: n)
    }
    return nil
}

final class HerdrSidebar {
    private let queue = DispatchQueue(label: "agent-clip.herdr-sidebar", qos: .utility)
    private var latest: (rows: [ClipRow], sequence: Int64)?
    private var lastSequence: Int64 = 0

    func submit(_ rows: [ClipRow], sequence: Int64) {
        queue.async {
            let scheduled = self.latest != nil
            self.latest = (rows, sequence)
            if !scheduled { self.queue.async { self.flush() } }
        }
    }

    private func flush() {
        guard let snapshot = latest else { return }
        latest = nil
        guard let panes = herdrRequest("pane.list")?["panes"] as? [Clip] else { return }
        let groups = GroupIndex(snapshot.rows)
        var pending: [String: Int] = [:]
        for row in snapshot.rows where row.machine == nil && row.pending && groups.blocker(for: row) == nil {
            pending[row.project, default: 0] += 1
        }
        var spaces: [String: Set<String>] = [:]
        var projects: [String: String] = [:]
        for pane in panes {
            guard let space = pane["workspace_id"] as? String else { continue }
            if spaces[space] == nil { spaces[space] = [] }
            if let cwd = (pane["cwd"] as? String) ?? (pane["foreground_cwd"] as? String) {
                let project = projects[cwd] ?? projectName(forDirectory: cwd)
                projects[cwd] = project
                spaces[space]?.insert(project)
            }
        }
        lastSequence = max(snapshot.sequence, lastSequence + 1)
        for (space, names) in spaces {
            let count = names.reduce(0) { $0 + (pending[$1] ?? 0) }
            let token: Any = count > 0 ? "📋 \(count)" as Any : NSNull()
            _ = herdrRequest("workspace.report_metadata", ["workspace_id": space, "source": "agent-clip",
                             "tokens": ["clips": token], "seq": lastSequence])
        }
    }
}

// MARK: - Herdr Desktop App state & switching

struct HerdrAppPaneTerminal: Equatable {
    let terminal: String
    let pane: String?
    let app: String?
    let subAgents: [String]
}

struct HerdrAppTab: Equatable {
    let id: String
    let name: String
    let active: Bool
    let terminals: [HerdrAppPaneTerminal]
}

struct HerdrAppSpace: Equatable {
    let id: String
    let name: String
    let folder: String?
    let machine: String?
    let active: Bool
    let tabs: [HerdrAppTab]
}

struct HerdrCoreTerminal: Equatable {
    let address: String
    let state: String
    let title: String
    let cwd: String?
    let app: String?
    let spaceID: String?
    let tabID: String?
}

struct HerdrSpaceCWD: Equatable {
    let cwd: String
    let project: String
}

enum HerdrTarget: Equatable {
    case liveTerminal(spaceID: String, spaceName: String, tabID: String, tabName: String,
                      paneID: String?, terminalID: String, isSubAgent: Bool,
                      spaceActive: Bool, tabActive: Bool)
    case terminalClosedSpaceOpen(spaceID: String, spaceName: String)
    case spaceOpen(spaceID: String, spaceName: String)
    case terminalAndSpaceClosed(spaceName: String?)
    case none
}

enum JumpFeedback: Equatable {
    case focusedTerminal(spaceName: String?, tabName: String?)
    case focusedSpace(spaceName: String, terminalClosed: Bool)
    case terminalAndSpaceClosed(spaceName: String?)
    case unavailable(String)
    case focusedExternal
}

private func herdrAppBinaryURL() -> URL? {
    let env = ProcessInfo.processInfo.environment
    if env["AGENT_CLIP_DISABLE_HERDR_APP"] == "1" { return nil }
    if let override = env["AGENT_CLIP_HERDR_APP_BIN"], !override.isEmpty {
        return FileManager.default.isExecutableFile(atPath: override) ? URL(fileURLWithPath: override) : nil
    }
    let home = FileManager.default.homeDirectoryForCurrentUser
    let candidates = [
        home.appendingPathComponent(".local/bin/herdr-app"),
        URL(fileURLWithPath: "/Applications/Herdr.app/Contents/MacOS/Herdr"),
        URL(fileURLWithPath: "/Applications/Herdr.app/Contents/MacOS/herdr-app"),
    ]
    return candidates.first { FileManager.default.isExecutableFile(atPath: $0.path) }
}

private let herdrAppTimeout: Double = {
    ProcessInfo.processInfo.environment["AGENT_CLIP_HERDR_APP_TIMEOUT"].flatMap(Double.init) ?? 3
}()

private func runHerdrApp(_ args: [String]) -> (ok: Bool, stdout: Data, stderr: String) {
    guard let bin = herdrAppBinaryURL() else { return (false, Data(), "herdr-app not installed") }
    return runTool(bin, args)
}

/// Folder of a terminal on another machine, which Herdr Core's local state file doesn't list.
private func remoteTerminalDirectory(_ address: String) -> String? {
    let env = ProcessInfo.processInfo.environment
    let bin = env["AGENT_CLIP_HC_BIN"].flatMap { $0.isEmpty ? nil : URL(fileURLWithPath: $0) }
        ?? FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent(".local/bin/hc")
    guard address.contains("/"), FileManager.default.isExecutableFile(atPath: bin.path) else { return nil }
    let res = runTool(bin, ["get", address, "--json"])
    guard res.ok, let reply = (try? JSONSerialization.jsonObject(with: res.stdout)) as? Clip else { return nil }
    let terminal = reply["terminal"] as? Clip ?? reply
    return ["last_cwd", "cwd"].lazy.compactMap { terminal[$0] as? String }.first { !$0.isEmpty }
}

private func runTool(_ bin: URL, _ args: [String]) -> (ok: Bool, stdout: Data, stderr: String) {
    precondition(!Thread.isMainThread)
    let p = Process()
    p.executableURL = bin
    p.arguments = args
    p.standardInput = FileHandle.nullDevice
    let outPipe = Pipe()
    let errPipe = Pipe()
    p.standardOutput = outPipe
    p.standardError = errPipe
    do { try p.run() } catch { return (false, Data(), error.localizedDescription) }
    final class Output { var data = Data() }
    let out = Output(), err = Output()
    let readers = DispatchGroup()
    for (pipe, output) in [(outPipe, out), (errPipe, err)] {
        DispatchQueue.global(qos: .userInitiated).async(group: readers) {
            output.data = pipe.fileHandleForReading.readDataToEndOfFile()
        }
    }
    // A stuck Herdr must not block jumps or later refreshes.
    guard readers.wait(timeout: .now() + herdrAppTimeout) == .success else {
        kill(p.processIdentifier, SIGKILL)
        return (false, Data(), "herdr-app did not respond")
    }
    p.waitUntilExit()
    let errText = String(decoding: err.data, as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
    return (p.terminationStatus == 0, out.data, errText)
}

private func collectSubAgents(_ raw: Any?) -> [String] {
    guard let list = raw as? [Any] else { return [] }
    var out: [String] = []
    for item in list {
        if let s = item as? String, !s.isEmpty {
            out.append(s)
        } else if let obj = item as? [String: Any] {
            if let s = (obj["terminal"] as? String) ?? (obj["address"] as? String), !s.isEmpty {
                out.append(s)
            }
            out.append(contentsOf: collectSubAgents(obj["sub_agents"]))
        }
    }
    return out
}

private func codexTitleMatches(_ title: String, name: String) -> Bool {
    var trimmed = title
    if let first = trimmed.unicodeScalars.first, (0x2800...0x28FF).contains(first.value) {
        let rest = trimmed.dropFirst()
        if rest.hasPrefix(" ") { trimmed = String(rest.dropFirst()) }
    }
    if trimmed.hasPrefix("Action Required | ") {
        trimmed = String(trimmed.dropFirst("Action Required | ".count))
    } else if trimmed.hasPrefix("["), let close = trimmed.firstIndex(of: "]") {
        let after = trimmed[trimmed.index(after: close)...]
        if after.hasPrefix(" Action Required | ") {
            trimmed = String(after.dropFirst(" Action Required | ".count))
        }
    }
    if trimmed == name { return true }
    if let range = trimmed.range(of: " | ", options: .backwards) {
        return String(trimmed[..<range.lowerBound]) == name
    }
    return false
}

private func isGenericDirPath(_ path: String, homePath: String) -> Bool {
    path.isEmpty || path == "/" || path == homePath
}

struct HerdrDesktopState: Equatable {
    struct LiveTerminalInfo: Equatable {
        let spaceID: String
        let spaceName: String
        let tabID: String
        let tabName: String
        let paneID: String?
        let isSubAgent: Bool
        let spaceActive: Bool
        let tabActive: Bool
    }

    static let empty = HerdrDesktopState(
        available: false,
        spaces: [],
        spacesByID: [:],
        liveTerminals: [:],
        coreByAddress: [:],
        spaceLiveCWDs: [:],
        spaceFolderFallback: [:],
        codexThreadsBySession: [:],
        focusedDirectory: nil,
        homePath: "",
        loadedAt: 0
    )

    let available: Bool
    let spaces: [HerdrAppSpace]
    let spacesByID: [String: HerdrAppSpace]
    let liveTerminals: [String: LiveTerminalInfo]
    let coreByAddress: [String: HerdrCoreTerminal]
    let spaceLiveCWDs: [String: [HerdrSpaceCWD]]
    let spaceFolderFallback: [String: HerdrSpaceCWD]
    let codexThreadsBySession: [String: String]
    let focusedDirectory: String?
    let homePath: String
    let loadedAt: Double

    static func load(includeStatus: Bool = true) -> HerdrDesktopState {
        precondition(!Thread.isMainThread)
        let loadedAt = Date().timeIntervalSince1970
        let lsRes = runHerdrApp(["ls"])
        guard lsRes.ok,
              let lsObj = (try? JSONSerialization.jsonObject(with: lsRes.stdout)) as? [String: Any],
              let rawSpaces = lsObj["spaces"] as? [[String: Any]] else {
            return .empty
        }
        let homePath = realPath(FileManager.default.homeDirectoryForCurrentUser.path)
        let core = loadCoreTerminals()
        var spaces: [HerdrAppSpace] = []
        var spacesByID: [String: HerdrAppSpace] = [:]
        var liveTerminals: [String: LiveTerminalInfo] = [:]
        var paneToTerminal: [String: String] = [:]

        for rawSpace in rawSpaces {
            guard let sid = rawSpace["id"] as? String, !sid.isEmpty else { continue }
            let sName = (rawSpace["name"] as? String) ?? ""
            let sFolder = rawSpace["folder"] as? String
            let sMachine = rawSpace["machine"] as? String
            let sActive = (rawSpace["active"] as? Bool) == true
            var tabs: [HerdrAppTab] = []
            for rawTab in (rawSpace["tabs"] as? [[String: Any]]) ?? [] {
                guard let tid = rawTab["id"] as? String, !tid.isEmpty else { continue }
                let tName = (rawTab["name"] as? String) ?? ""
                let tActive = (rawTab["active"] as? Bool) == true
                var terms: [HerdrAppPaneTerminal] = []
                for rawTerm in (rawTab["terminals"] as? [[String: Any]]) ?? [] {
                    guard let addr = rawTerm["terminal"] as? String, !addr.isEmpty else { continue }
                    let pane = (rawTerm["pane"] as? String).flatMap { $0.isEmpty ? nil : $0 }
                    let app = rawTerm["app"] as? String
                    let subs = collectSubAgents(rawTerm["sub_agents"])
                    terms.append(HerdrAppPaneTerminal(terminal: addr, pane: pane, app: app, subAgents: subs))
                    if let pane { paneToTerminal[pane] = addr }
                    liveTerminals[addr] = LiveTerminalInfo(
                        spaceID: sid, spaceName: sName, tabID: tid, tabName: tName,
                        paneID: pane, isSubAgent: false, spaceActive: sActive, tabActive: tActive
                    )
                    for sub in subs {
                        liveTerminals[sub] = LiveTerminalInfo(
                            spaceID: sid, spaceName: sName, tabID: tid, tabName: tName,
                            paneID: pane, isSubAgent: true, spaceActive: sActive, tabActive: tActive
                        )
                    }
                }
                tabs.append(HerdrAppTab(id: tid, name: tName, active: tActive, terminals: terms))
            }
            let space = HerdrAppSpace(id: sid, name: sName, folder: sFolder, machine: sMachine, active: sActive, tabs: tabs)
            spaces.append(space)
            spacesByID[sid] = space
        }

        // Precompute canonical CWDs and project names off-main so UI resolution never hits disk.
        var canonCache: [String: String] = [:]
        var projCache: [String: String] = [:]
        func resolveCWD(_ raw: String) -> HerdrSpaceCWD? {
            guard !raw.isEmpty else { return nil }
            let canon = canonCache[raw] ?? {
                let c = realPath(raw)
                canonCache[raw] = c
                return c
            }()
            guard !isGenericDirPath(canon, homePath: homePath) else { return nil }
            let proj = projCache[canon] ?? {
                let p = projectName(forDirectory: canon)
                projCache[canon] = p
                return p
            }()
            return HerdrSpaceCWD(cwd: canon, project: proj)
        }

        var spaceLiveCWDs: [String: [HerdrSpaceCWD]] = [:]
        var spaceFolderFallback: [String: HerdrSpaceCWD] = [:]
        for space in spaces {
            if space.machine != nil {
                if let folder = space.folder, !folder.isEmpty, folder != "/" {
                    let name = (folder as NSString).lastPathComponent
                    spaceFolderFallback[space.id] = HerdrSpaceCWD(cwd: folder, project: name)
                }
                continue
            }
            var cwds: [HerdrSpaceCWD] = []
            for tab in space.tabs {
                for term in tab.terminals {
                    if let raw = core[term.terminal]?.cwd, let resolved = resolveCWD(raw) {
                        cwds.append(resolved)
                    }
                }
            }
            if !cwds.isEmpty {
                spaceLiveCWDs[space.id] = cwds
            } else if let folder = space.folder, let resolved = resolveCWD(folder) {
                spaceFolderFallback[space.id] = resolved
            }
        }

        var focusedDir: String?
        if includeStatus {
            let stRes = runHerdrApp(["status"])
            if stRes.ok, let stObj = (try? JSONSerialization.jsonObject(with: stRes.stdout)) as? [String: Any] {
                if let pane = stObj["focused_pane"] as? String,
                   let term = paneToTerminal[pane],
                   let dir = core[term]?.cwd ?? remoteTerminalDirectory(term), !dir.isEmpty {
                    focusedDir = dir
                } else if let agent = stObj["agent"] as? String,
                          let dir = core[agent]?.cwd, !dir.isEmpty {
                    focusedDir = dir
                }
            }
            if focusedDir == nil, let activeSpace = spaces.first(where: \.active) {
                let activeTab = activeSpace.tabs.first(where: \.active) ?? activeSpace.tabs.first
                if let term = activeTab?.terminals.first?.terminal, let dir = core[term]?.cwd, !dir.isEmpty {
                    focusedDir = dir
                } else if let folder = activeSpace.folder, !folder.isEmpty {
                    focusedDir = folder
                }
            }
        }

        let codexMap = loadCodexThreadMap(core: core)
        return HerdrDesktopState(
            available: true,
            spaces: spaces,
            spacesByID: spacesByID,
            liveTerminals: liveTerminals,
            coreByAddress: core,
            spaceLiveCWDs: spaceLiveCWDs,
            spaceFolderFallback: spaceFolderFallback,
            codexThreadsBySession: codexMap,
            focusedDirectory: focusedDir,
            homePath: homePath,
            loadedAt: loadedAt
        )
    }

    private static func loadCoreTerminals() -> [String: HerdrCoreTerminal] {
        let env = ProcessInfo.processInfo.environment
        let home = FileManager.default.homeDirectoryForCurrentUser
        let stateDir = env["XDG_STATE_HOME"].flatMap { $0.isEmpty ? nil : URL(fileURLWithPath: $0) }
            ?? home.appendingPathComponent(".local/state")
        let url = stateDir.appendingPathComponent("herdr-core/default/terminals.json")
        guard let data = try? Data(contentsOf: url),
              let obj = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any],
              let map = obj["terminals"] as? [String: [String: Any]] else {
            return [:]
        }
        var out: [String: HerdrCoreTerminal] = [:]
        for raw in map.values {
            guard let addr = raw["address"] as? String, !addr.isEmpty else { continue }
            let state = (raw["state"] as? String) ?? ""
            let title = (raw["title"] as? String) ?? ""
            let lastCwd = (raw["last_cwd"] as? String).flatMap { $0.isEmpty ? nil : $0 }
            let cwd = lastCwd ?? (raw["cwd"] as? String).flatMap { $0.isEmpty ? nil : $0 }
            let app = (raw["status"] as? [String: Any])?["app"] as? String
            let labels = raw["labels"] as? [String: String]
            let spaceID = labels?["herdr.space"].flatMap { $0.isEmpty ? nil : $0 }
            let tabID = labels?["herdr.tab"].flatMap { $0.isEmpty ? nil : $0 }
            out[addr] = HerdrCoreTerminal(
                address: addr, state: state, title: title, cwd: cwd,
                app: app, spaceID: spaceID, tabID: tabID
            )
        }
        return out
    }

    private static func loadCodexThreadMap(core: [String: HerdrCoreTerminal]) -> [String: String] {
        let env = ProcessInfo.processInfo.environment
        let home = FileManager.default.homeDirectoryForCurrentUser
        let codexDir = env["CODEX_HOME"].flatMap { $0.isEmpty ? nil : URL(fileURLWithPath: $0) }
            ?? home.appendingPathComponent(".codex")
        let url = codexDir.appendingPathComponent("session_index.jsonl")
        guard let text = try? String(contentsOf: url, encoding: .utf8) else { return [:] }
        var names: [String: String] = [:]
        for line in text.split(separator: "\n") {
            guard let data = line.data(using: .utf8),
                  let obj = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any],
                  let id = obj["id"] as? String,
                  let name = obj["thread_name"] as? String else { continue }
            names[id] = name.trimmingCharacters(in: .whitespacesAndNewlines)
        }
        var nameCounts: [String: Int] = [:]
        for name in names.values where !name.isEmpty { nameCounts[name, default: 0] += 1 }
        let liveCodex = core.values.filter { $0.state == "live" && $0.app == "codex" }
        var out: [String: String] = [:]
        for (id, name) in names where !name.isEmpty && nameCounts[name] == 1 {
            let matches = liveCodex.filter { codexTitleMatches($0.title, name: name) }
            if matches.count == 1 { out[id] = matches[0].address }
        }
        return out
    }

    func resolve(for row: ClipRow) -> HerdrTarget {
        guard available else { return .none }
        let effectiveTerm: String? = row.hcTerminal ?? {
            guard row.machine == nil, row.tty == nil, row.herdrPane == nil, row.agent == "codex",
                  let sid = row.sessionID else { return nil }
            return codexThreadsBySession[sid]
        }()

        if let term = effectiveTerm, let loc = liveTerminals[term] {
            return .liveTerminal(
                spaceID: loc.spaceID, spaceName: loc.spaceName, tabID: loc.tabID, tabName: loc.tabName,
                paneID: loc.paneID, terminalID: term, isSubAgent: loc.isSubAgent,
                spaceActive: loc.spaceActive, tabActive: loc.tabActive
            )
        }

        // Only a recorded Herdr origin can be reported closed, and only by a newer listing.
        if row.hcTerminal != nil || row.hcSpace != nil {
            guard row.ts <= loadedAt else { return .none }
            return openSpace(for: row).map { .terminalClosedSpaceOpen(spaceID: $0.id, spaceName: $0.name) }
                ?? .terminalAndSpaceClosed(spaceName: row.hcSpaceName)
        }
        // A clip with its own pane or tty, or an unidentified Codex session, may still have a live terminal.
        // On another machine, none of those can be reached from here, so its open space is the best answer.
        guard row.machine != nil || !row.canJump, let space = openSpace(for: row) else { return .none }
        return .spaceOpen(spaceID: space.id, spaceName: space.name)
    }

    func openSpace(forProject project: String) -> HerdrAppSpace? {
        guard available, !project.isEmpty, project != "system", project != "misc" else { return nil }
        var best: (tier: Int, matches: Int, exactName: Bool, active: Bool, space: HerdrAppSpace)?
        for space in spaces where space.machine == nil {
            let cwds = spaceLiveCWDs[space.id] ?? []
            var tier = 0
            var matches = 0
            for item in cwds where item.project.caseInsensitiveCompare(project) == .orderedSame {
                tier = 2
                matches += 1
            }
            if tier == 0, let fallback = spaceFolderFallback[space.id],
               fallback.project.caseInsensitiveCompare(project) == .orderedSame {
                tier = 1
                matches = 1
            }
            let exactName = space.name.caseInsensitiveCompare(project) == .orderedSame
            if tier == 0 && exactName {
                tier = 1
                matches = 1
            }
            guard tier > 0 else { continue }
            let candidate = (tier, matches, exactName, space.active, space)
            if let cur = best {
                let better = candidate.0 != cur.0 ? candidate.0 > cur.0
                    : candidate.1 != cur.1 ? candidate.1 > cur.1
                    : candidate.2 != cur.2 ? candidate.2
                    : candidate.3 && !cur.3
                if better { best = candidate }
            } else {
                best = candidate
            }
        }
        return best?.space
    }

    /// The space a clip came from, else an open one in the same directory or project.
    func openSpace(for row: ClipRow) -> HerdrAppSpace? {
        // 1. Exact saved space ID from clip origin.
        if let saved = row.hcSpace, let space = spacesByID[saved] { return space }
        // 2. Finished terminal record still present in herdr-core's terminals.json.
        if let term = row.hcTerminal, let sid = coreByAddress[term]?.spaceID, let space = spacesByID[sid] { return space }
        // 3. Match open spaces on the clip's machine by live terminal directories (space.folder
        // goes stale). Only local terminals report a directory here.
        let wantCWD = isGenericDirPath(row.canonicalCWD, homePath: homePath) ? nil : row.canonicalCWD
        let wantProject = (!row.project.isEmpty && row.project != "system" && row.project != "misc") ? row.project : nil
        let wantName = row.hcSpaceName

        var best: (tier: Int, matches: Int, exactName: Bool, active: Bool, space: HerdrAppSpace)?
        for space in spaces where space.machine == row.machine {
            let cwds = spaceLiveCWDs[space.id] ?? []
            var tier = 0
            var matches = 0
            for item in cwds {
                var t = 0
                // A shared parent folder is not a match: it may hold unrelated projects.
                if let wantCWD, item.cwd == wantCWD {
                    t = 3
                } else if let wantProject, item.project.caseInsensitiveCompare(wantProject) == .orderedSame {
                    t = 2
                }
                if t > 0 {
                    if t > tier { tier = t; matches = 1 }
                    else if t == tier { matches += 1 }
                }
            }
            if tier == 0, cwds.isEmpty, let fallback = spaceFolderFallback[space.id] {
                if let wantCWD, fallback.cwd == wantCWD {
                    tier = 2; matches = 1
                } else if let wantProject, fallback.project.caseInsensitiveCompare(wantProject) == .orderedSame {
                    tier = 1; matches = 1
                }
            }
            let exactName = (wantName.map { space.name.caseInsensitiveCompare($0) == .orderedSame } ?? false)
                || (wantProject.map { space.name.caseInsensitiveCompare($0) == .orderedSame } ?? false)
            if tier == 0 && exactName { tier = 1; matches = 1 }
            guard tier > 0 else { continue }
            let candidate = (tier, matches, exactName, space.active, space)
            if let cur = best {
                let better = candidate.0 != cur.0 ? candidate.0 > cur.0
                    : candidate.1 != cur.1 ? candidate.1 > cur.1
                    : candidate.2 != cur.2 ? candidate.2
                    : candidate.3 && !cur.3
                if better { best = candidate }
            } else {
                best = candidate
            }
        }
        return best?.space
    }
}

final class HerdrDesktopMonitor {
    private let queue = DispatchQueue(label: "agent-clip.herdr-desktop", qos: .utility)
    private(set) var current: HerdrDesktopState = .empty
    private var refreshing = false
    private var refreshAgain = false
    var onUpdate: ((HerdrDesktopState) -> Void)?

    func publish(_ state: HerdrDesktopState) {
        dispatchPrecondition(condition: .onQueue(.main))
        guard state != current else { return }
        current = state
        onUpdate?(state)
    }

    func refreshAsync(includeStatus: Bool = false) {
        dispatchPrecondition(condition: .onQueue(.main))
        guard !refreshing else {
            refreshAgain = true
            return
        }
        refreshing = true
        queue.async {
            let state = HerdrDesktopState.load(includeStatus: includeStatus)
            DispatchQueue.main.async {
                self.refreshing = false
                let repeatRefresh = self.refreshAgain
                self.refreshAgain = false
                self.publish(state)
                if repeatRefresh { self.refreshAsync(includeStatus: includeStatus) }
            }
        }
    }
}

func herdrFocusedDirectory(_ desktop: HerdrDesktopState = .load(includeStatus: true)) -> String? {
    if let dir = desktop.focusedDirectory, !dir.isEmpty { return dir }
    guard let panes = herdrRequest("pane.list")?["panes"] as? [Clip] else { return nil }
    let focused = panes.first { ($0["focused"] as? Bool) == true || ($0["is_focused"] as? Bool) == true } ?? panes.first
    return (focused?["foreground_cwd"] as? String) ?? (focused?["cwd"] as? String)
}

enum FrontTerminalSource: String {
    case terminal = "com.apple.Terminal"
    case iterm = "com.googlecode.iterm2"
    case ghostty = "com.mitchellh.ghostty"
    case herdr = "dev.herdr.app"
}

/// Capture the target before showing the picker changes the frontmost application.
func frontTerminalSource() -> FrontTerminalSource? {
    NSWorkspace.shared.frontmostApplication?.bundleIdentifier.flatMap(FrontTerminalSource.init(rawValue:))
}

func directory(from source: FrontTerminalSource) -> String? {
    if source == .herdr { return herdrFocusedDirectory() }
    let events = TerminalEvents(source)
    let object: NSAppleEventDescriptor
    switch source {
    case .terminal:
        let window = objectSpecifier("cwin", in: .null(), form: "indx", NSAppleEventDescriptor(int32: 1))
        object = events.property("ttty", of: events.property("tcnt", of: window))
    case .iterm:
        object = events.property("Stty", of: events.property("Wcsn", of: events.property("Crwn")))
    case .ghostty:
        let tab = events.property("GWsT", of: events.property("GFWn"))
        return events.get(events.property("Gwdr", of: events.property("GTfT", of: tab)))?.stringValue
    case .herdr: return nil
    }
    guard let tty = events.get(object)?.stringValue, tty.hasPrefix("/dev/") else { return nil }
    return shellDirectory(onTTY: tty)
}

func fourCC(_ s: String) -> FourCharCode { s.utf8.reduce(0) { $0 << 8 | FourCharCode($1) } }

func objectSpecifier(_ want: String, in container: NSAppleEventDescriptor, form: String,
                     _ data: NSAppleEventDescriptor) -> NSAppleEventDescriptor {
    let rec = NSAppleEventDescriptor.record()
    rec.setDescriptor(NSAppleEventDescriptor(typeCode: fourCC(want)), forKeyword: AEKeyword(keyAEDesiredClass))
    rec.setDescriptor(container, forKeyword: AEKeyword(keyAEContainer))
    rec.setDescriptor(NSAppleEventDescriptor(enumCode: fourCC(form)), forKeyword: AEKeyword(keyAEKeyForm))
    rec.setDescriptor(data, forKeyword: AEKeyword(keyAEKeyData))
    return rec.coerce(toDescriptorType: DescType(typeObjectSpecifier)) ?? rec
}

/// Target-specific object and command codes come from the applications' scripting dictionaries.
struct TerminalEvents {
    let target: NSAppleEventDescriptor
    init(_ source: FrontTerminalSource) { target = NSAppleEventDescriptor(bundleIdentifier: source.rawValue) }

    func property(_ code: String, of object: NSAppleEventDescriptor = .null()) -> NSAppleEventDescriptor {
        objectSpecifier("prop", in: object, form: "prop", NSAppleEventDescriptor(typeCode: fourCC(code)))
    }

    @discardableResult
    func send(_ suite: String, _ command: String, to object: NSAppleEventDescriptor,
              value: NSAppleEventDescriptor? = nil) -> NSAppleEventDescriptor? {
        dispatchPrecondition(condition: .notOnQueue(.main))
        let event = NSAppleEventDescriptor(eventClass: fourCC(suite), eventID: fourCC(command), targetDescriptor: target,
                                           returnID: AEReturnID(kAutoGenerateReturnID), transactionID: AETransactionID(kAnyTransactionID))
        event.setParam(object, forKeyword: AEKeyword(keyDirectObject))
        if let value { event.setParam(value, forKeyword: AEKeyword(keyAEData)) }
        guard let reply = try? event.sendEvent(options: [.waitForReply, .neverInteract], timeout: 1),
              reply.paramDescriptor(forKeyword: AEKeyword(keyErrorNumber))?.int32Value ?? 0 == 0 else { return nil }
        return reply.paramDescriptor(forKeyword: AEKeyword(keyDirectObject))
    }

    func get(_ object: NSAppleEventDescriptor) -> NSAppleEventDescriptor? { send("core", "getd", to: object) }

    func elements(_ code: String, of container: NSAppleEventDescriptor = .null()) -> [NSAppleEventDescriptor] {
        var all = fourCC("all ")
        guard let ordinal = NSAppleEventDescriptor(descriptorType: typeAbsoluteOrdinal, bytes: &all, length: 4),
              let list = get(objectSpecifier(code, in: container, form: "indx", ordinal)) else { return [] }
        return (0..<list.numberOfItems).compactMap { list.atIndex($0 + 1) }
    }
}

/// Working directory of the innermost shell on a tty, via libproc (no ps/lsof processes).
func shellDirectory(onTTY tty: String) -> String? {
    precondition(!Thread.isMainThread)
    var st = stat()
    guard stat(tty, &st) == 0 else { return nil }
    var pids = [pid_t](repeating: 0, count: 256)
    let bytes = proc_listpids(UInt32(PROC_TTY_ONLY), UInt32(st.st_rdev), &pids, Int32(pids.count * MemoryLayout<pid_t>.size))
    guard bytes > 0 else { return nil }
    let shells = pids.prefix(Int(bytes) / MemoryLayout<pid_t>.size).filter { pid in
        guard pid > 0 else { return false }
        var name = [CChar](repeating: 0, count: 256)
        proc_name(pid, &name, UInt32(name.count))
        return shellNames.contains(String(cString: name))
    }
    // The innermost (newest) shell on the tty reflects the latest `cd`.
    guard let pid = shells.max() else { return nil }
    var info = proc_vnodepathinfo()
    let size = Int32(MemoryLayout<proc_vnodepathinfo>.size)
    guard proc_pidinfo(pid, PROC_PIDVNODEPATHINFO, 0, &info, size) == size else { return nil }
    return withUnsafeBytes(of: info.pvi_cdir.vip_path) { raw in
        String(cString: raw.bindMemory(to: CChar.self).baseAddress!)
    }
}

// MARK: - Jump to the agent's terminal

func bsdInfo(_ pid: pid_t) -> proc_bsdinfo? {
    var info = proc_bsdinfo()
    let size = Int32(MemoryLayout<proc_bsdinfo>.size)
    return proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &info, size) == size ? info : nil
}

/// The app showing a tty: walks up from a process on it to the first regular app (shell → login → app).
func hostApp(ofTTY tty: String) -> NSRunningApplication? {
    precondition(!Thread.isMainThread)
    var st = stat()
    guard stat(tty, &st) == 0 else { return nil }
    var pids = [pid_t](repeating: 0, count: 256)
    let bytes = proc_listpids(UInt32(PROC_TTY_ONLY), UInt32(st.st_rdev), &pids, Int32(pids.count * MemoryLayout<pid_t>.size))
    guard bytes > 0 else { return nil }
    for start in pids.prefix(Int(bytes) / MemoryLayout<pid_t>.size) where start > 0 {
        var pid = start
        for _ in 0..<32 {
            if let app = NSRunningApplication(processIdentifier: pid), app.activationPolicy == .regular { return app }
            guard let info = bsdInfo(pid), info.pbi_ppid > 1 else { break }
            pid = pid_t(info.pbi_ppid)
        }
    }
    return nil
}

/// Search only descendants of terminal hosts, starting with the frontmost host. A
/// detached herdr server has no tty; a client inherits the tty of its terminal.
func herdrClientTTY(preferred: pid_t?) -> String? {
    let hosts = NSWorkspace.shared.runningApplications.filter {
        guard let id = $0.bundleIdentifier else { return false }
        return FrontTerminalSource(rawValue: id) != nil ||
            ["net.kovidgoyal.kitty", "org.alacritty", "com.github.wez.wezterm", "com.microsoft.VSCode",
             "dev.warp.Warp-Stable"].contains(id)
    }
    var pending = hosts.map(\.processIdentifier)
    if let preferred { pending.append(preferred) }
    var seen = Set<pid_t>()
    while let pid = pending.popLast() {
        guard seen.insert(pid).inserted else { continue }
        var name = [CChar](repeating: 0, count: 64)
        proc_name(pid, &name, UInt32(name.count))
        if String(cString: name) == "herdr", let info = bsdInfo(pid), info.e_tdev != UInt32.max, info.e_tdev != 0,
           let dev = devname(dev_t(bitPattern: info.e_tdev), mode_t(S_IFCHR)) { return "/dev/" + String(cString: dev) }
        var children = [pid_t](repeating: 0, count: 16)
        while true {
            let count = Int(proc_listchildpids(pid, &children, Int32(children.count * MemoryLayout<pid_t>.stride)))
            if count < children.count {
                pending.append(contentsOf: children.prefix(max(0, count)).filter { $0 > 0 })
                break
            }
            children = [pid_t](repeating: 0, count: children.count * 2)
        }
    }
    return nil
}

func revealTerminal(tty: String, app: NSRunningApplication, cwd: String?) {
    defer { DispatchQueue.main.async { activate(app) } }
    guard let id = app.bundleIdentifier, let source = FrontTerminalSource(rawValue: id) else { return }
    let events = TerminalEvents(source)
    switch source {
    case .herdr: return
    case .ghostty:
        let terminals = events.elements("Gtrm")
        if let exact = terminals.first(where: { events.get(events.property("Gtty", of: $0))?.stringValue == tty }) {
            events.send("Ghst", "Fcus", to: exact)
            return
        }
        // Older Ghostty versions expose only the terminal directory.
        guard let cwd else { return }
        let want = realPath(cwd)
        let project = projectName(forDirectory: cwd)
        var best: (score: Int, terminal: NSAppleEventDescriptor)?
        for terminal in terminals {
            guard let path = events.get(events.property("Gwdr", of: terminal))?.stringValue, !path.isEmpty else { continue }
            let dir = realPath(path)
            let score = dir == want ? Int.max : want.hasPrefix(dir.hasSuffix("/") ? dir : dir + "/") ? dir.count
                : projectName(forDirectory: dir) == project ? 1 : 0
            if score > (best?.score ?? 0) { best = (score, terminal) }
        }
        if let best { events.send("Ghst", "Fcus", to: best.terminal) }
    case .iterm, .terminal:
        for window in events.elements("cwin") {
            for tab in events.elements(source == .iterm ? "Trmt" : "ttab", of: window) {
                if source == .terminal {
                    guard events.get(events.property("ttty", of: tab))?.stringValue == tty else { continue }
                    events.send("core", "setd", to: events.property("tbsl", of: tab), value: NSAppleEventDescriptor(boolean: true))
                    events.send("core", "setd", to: events.property("pidx", of: window), value: NSAppleEventDescriptor(int32: 1))
                } else {
                    guard let session = events.elements("Trms", of: tab).first(where: {
                        events.get(events.property("Stty", of: $0))?.stringValue == tty
                    }) else { continue }
                    for object in [window, tab, session] { events.send("Itrm", "slct", to: object) }
                }
                return
            }
        }
    }
}

func activate(_ app: NSRunningApplication) {
    if NSApp.isActive, #available(macOS 14.0, *) {
        NSApp.yieldActivation(to: app)
    }
    guard let url = app.bundleURL else {
        app.activate()
        return
    }
    let config = NSWorkspace.OpenConfiguration()
    config.activates = true
    NSWorkspace.shared.openApplication(at: url, configuration: config)
}

func activateHerdrApp() {
    if let app = NSRunningApplication.runningApplications(withBundleIdentifier: "dev.herdr.app").first {
        DispatchQueue.main.async { activate(app) }
    }
}

func focusHerdrSpace(spaceID: String, spaceName: String, onFeedback: ((JumpFeedback) -> Void)? = nil) {
    DispatchQueue.global(qos: .userInitiated).async {
        let res = runHerdrApp(["do", "space.select", "--id", spaceID])
        if res.ok {
            activateHerdrApp()
            DispatchQueue.main.async { onFeedback?(.focusedSpace(spaceName: spaceName, terminalClosed: false)) }
        } else {
            DispatchQueue.main.async { onFeedback?(.unavailable("Could not switch to Herdr space \(spaceName)")) }
        }
    }
}

/// Brings forward the session that queued a clip: its Herdr desktop terminal/space,
/// herdr TUI pane, or its terminal tab. Never falls back to a recycled tty for Herdr clips.
/// `guessSpace` allows an open space for the same project once the terminal cannot be found.
func jumpToOrigin(_ row: ClipRow,
                  guessSpace: Bool = true,
                  onState: ((HerdrDesktopState) -> Void)? = nil,
                  onFeedback: ((JumpFeedback) -> Void)? = nil) {
    let frontPID = NSWorkspace.shared.frontmostApplication?.processIdentifier
    DispatchQueue.global(qos: .userInitiated).async {
        let herdrState = HerdrDesktopState.load(includeStatus: false)
        if let onState { DispatchQueue.main.async { onState(herdrState) } }

        let target = herdrState.resolve(for: row)
        switch target {
        case let .liveTerminal(spaceID, spaceName, tabID, tabName, paneID, terminalID, isSubAgent, spaceActive, tabActive):
            if !spaceActive { _ = runHerdrApp(["do", "space.select", "--id", spaceID]) }
            if !tabActive { _ = runHerdrApp(["do", "tab.select", "--id", tabID]) }
            let focused: Bool
            if isSubAgent {
                focused = runHerdrApp(["do", "agent.focus", "--terminal", terminalID]).ok
            } else if let paneID {
                focused = runHerdrApp(["do", "pane.focus", "--pane", paneID]).ok
                    || runHerdrApp(["do", "pane.focus", "--terminal", terminalID]).ok
            } else {
                focused = runHerdrApp(["do", "pane.focus", "--terminal", terminalID]).ok
                    || runHerdrApp(["do", "agent.focus", "--terminal", terminalID]).ok
            }
            if focused {
                activateHerdrApp()
                DispatchQueue.main.async { onFeedback?(.focusedTerminal(spaceName: spaceName, tabName: tabName)) }
                return
            }
            // Terminal closed between ls and focus: fall back to the space if it's still open.
            if runHerdrApp(["do", "space.select", "--id", spaceID]).ok {
                activateHerdrApp()
                DispatchQueue.main.async { onFeedback?(.focusedSpace(spaceName: spaceName, terminalClosed: true)) }
            } else {
                DispatchQueue.main.async { onFeedback?(.terminalAndSpaceClosed(spaceName: spaceName)) }
            }
            return

        case let .terminalClosedSpaceOpen(spaceID, spaceName):
            if runHerdrApp(["do", "space.select", "--id", spaceID]).ok {
                activateHerdrApp()
                DispatchQueue.main.async { onFeedback?(.focusedSpace(spaceName: spaceName, terminalClosed: true)) }
            } else {
                DispatchQueue.main.async { onFeedback?(.terminalAndSpaceClosed(spaceName: spaceName)) }
            }
            return

        case let .terminalAndSpaceClosed(spaceName):
            DispatchQueue.main.async { onFeedback?(.terminalAndSpaceClosed(spaceName: spaceName)) }
            return

        case .spaceOpen, .none:
            break
        }

        // Herdr TUI pane, or a Herdr app too old to list its terminals.
        if row.herdrPane != nil || (!herdrState.available && row.canFocusHerdr), let p = cliProcess(["focus", "@\(row.id)"]) {
            let out = Pipe()
            p.standardOutput = out
            if (try? p.run()) != nil {
                let which = String(decoding: out.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
                    .trimmingCharacters(in: .whitespacesAndNewlines)
                p.waitUntilExit()
                if p.terminationStatus == 0, which.hasPrefix("herdr-app") {
                    activateHerdrApp()
                    DispatchQueue.main.async { onFeedback?(.focusedTerminal(spaceName: nil, tabName: nil)) }
                    return
                }
                if p.terminationStatus == 0, which == "herdr", let client = herdrClientTTY(preferred: frontPID),
                   let app = hostApp(ofTTY: client) {
                    revealTerminal(tty: client, app: app, cwd: nil)
                    DispatchQueue.main.async { onFeedback?(.focusedExternal) }
                    return
                }
            }
        }

        if let machine = row.machine {
            DispatchQueue.main.async { onFeedback?(.unavailable("No open Herdr space on \(machine) matches this clip")) }
            return
        }

        // Never fall through to a potentially recycled tty when the clip originated in Herdr desktop app.
        if row.hcTerminal != nil || row.hcSpace != nil {
            DispatchQueue.main.async {
                onFeedback?(.unavailable(herdrState.available ? "Origin terminal and space are closed" : "Herdr is not running"))
            }
            return
        }

        if let tty = row.tty, let app = hostApp(ofTTY: tty) {
            revealTerminal(tty: tty, app: app, cwd: row.cwd)
            DispatchQueue.main.async { onFeedback?(.focusedExternal) }
            return
        }
        if guessSpace, let space = herdrState.openSpace(for: row) {
            focusHerdrSpace(spaceID: space.id, spaceName: space.name, onFeedback: onFeedback)
            return
        }
        let message = row.canJump && row.tty == nil && row.herdrPane == nil
            ? "Could not identify the terminal that queued this" : "Origin terminal is closed or unavailable"
        DispatchQueue.main.async { onFeedback?(.unavailable(message)) }
    }
}

func preview(_ cmd: String, width: Int = 60) -> String {
    let lines = cmd.trimmingCharacters(in: .whitespacesAndNewlines).components(separatedBy: "\n")
    var line = lines.first ?? ""
    if line.count > width { line = String(line.prefix(width - 1)) + "…" }
    else if lines.count > 1 { line += " …" }
    return line
}

// MARK: - Shared actions

/// The pasteboard gets the command the user actually clicked. Under the lock, ensure its
/// copy event can still be attributed to that revision and that its group is still ready.
func validateClipCopy(id: Int, lines: [StoreLine], expected: ClipRow? = nil) throws {
    let curPeriod = currentPeriod()
    guard let c = lines.lazy.compactMap(\.clip).first(where: { clipID($0) == id }),
          c["archived"] as? Bool != true else {
        let label = lines.lazy.compactMap(\.clip).first(where: { clipID($0) == id })
            .map { clipDisplayLabel($0, currentPeriod: curPeriod) } ?? "#\(id)"
        throw StoreError(message: "Clip \(label) is archived or no longer available.")
    }
    if let expected, !expected.matchesReview(c) {
        throw StoreError(message: "Clip \(expected.displayLabel(currentPeriod: curPeriod)) changed. Review it again.")
    }
    guard ClipRow.usable(c) else { throw StoreError(message: "Clip is expired or redacted. Replace it or archive it.") }
    guard let group = c["group"] as? String, !group.isEmpty else { return }
    let cwd = realPath(c["cwd"] as? String ?? "")
    for line in lines {
        guard let other = line.clip, clipID(other) < id, other["archived"] as? Bool != true,
              other["group"] as? String == group, clipMachine(other) == clipMachine(c),
              (other["project"] as? String ?? "") == (c["project"] as? String ?? ""),
              clipStatus(other) != "succeeded", realPath(other["cwd"] as? String ?? "") == cwd else { continue }
        throw StoreError(message: "Finish or archive \(clipDisplayLabel(other, currentPeriod: curPeriod)) before copying this group step.")
    }
}

private let attemptFields = ["exit_code", "completed_at", "duration_ms", "output_tail", "user_note", "edited"]

/// Match the CLI's treatment of the current command and all prior revisions.
private func redactCommand(_ c: inout Clip) {
    func scrub(_ value: Any) -> Any {
        if let entries = value as? [Any] { return entries.map(scrub) }
        if var item = value as? Clip {
            if item["cmd"] != nil { item["cmd"] = "[redacted]" }
            for key in ["output_tail", "note", "user_note"] { item.removeValue(forKey: key) }
            return item.mapValues(scrub)
        }
        return value
    }
    if let history = c["history"] { c["history"] = scrub(history) }
    for key in ["output_tail", "note", "user_note"] { c.removeValue(forKey: key) }
    c["cmd"] = "[redacted]"
    c["redacted"] = true
}

enum ClipEdit {
    case copy(ClipRow), archive, restore, status(String)

    var requiresReady: Bool {
        switch self {
        case .copy: return true
        case .status(let target): return target != "queued"
        default: return false
        }
    }

    func apply(to c: inout Clip) throws -> Bool {
        switch self {
        case .archive, .restore: break
        default:
            guard ClipRow.usable(c), !requiresReady || c["archived"] as? Bool != true else {
                throw StoreError(message: "Clip \(clipDisplayLabel(c)) is unavailable. Replace or restore it first.")
            }
        }
        let prior = clipStatus(c)
        var details: Clip = [:]
        let action: String
        switch self {
        case .copy:
            action = "copied"
            c["copies"] = ((c["copies"] as? [Any]) ?? []) + [Date().timeIntervalSince1970]
            if ["queued", "copied", "inserted"].contains(prior) { c["status"] = "copied" }
        case .archive, .restore:
            let archive: Bool
            if case .archive = self { archive = true } else { archive = false }
            guard (c["archived"] as? Bool ?? false) != archive else { return false }
            action = archive ? "archive" : "restore"
            details = ["archived": !archive, "exit_code": c["exit_code"] ?? NSNull(),
                       "completed_at": c["completed_at"] ?? NSNull()]
            c["archived"] = archive
        case .status("queued"):
            guard prior != "queued" || c["archived"] as? Bool == true else { return false }
            guard let revision = (c["revision"] ?? 0) as? Int, revision >= 0, revision < Int.max else {
                throw StoreError(message: "Clip \(clipDisplayLabel(c)) has reached its revision limit.")
            }
            action = "requeue"
            details = ["archived": c["archived"] ?? false, "exit_code": c["exit_code"] ?? NSNull(),
                       "completed_at": c["completed_at"] ?? NSNull()]
            c["status"] = "queued"
            c["revision"] = revision + 1
            c["archived"] = false
            for key in attemptFields {
                if let value = c.removeValue(forKey: key) { details[key] = value }
            }
        case .status(let state):
            let code = state == "succeeded" ? 0 : 1
            guard prior != state || c["exit_code"] as? Int != code else { return false }
            action = state
            for key in attemptFields { c.removeValue(forKey: key) }
            c["status"] = state
            c["exit_code"] = code
            c["completed_at"] = Date().timeIntervalSince1970
            details["exit_code"] = code
            if c["ephemeral"] as? Bool == true { redactCommand(&c) }
        }
        recordEvent(&c, action: action, from: prior, details: details)
        return true
    }

    @discardableResult
    func persist(_ ids: Set<Int>, expected selection: [Int: ClipRow] = [:]) -> [Clip] {
        let expected: [Int: ClipRow]
        if case .copy(let row) = self {
            guard ids == [row.id] else {
                reportStoreError(StoreError(message: "The copied command does not match the selection."))
                return []
            }
            expected = [row.id: row]
        } else {
            expected = selection
        }
        let validate: (([StoreLine]) throws -> Void)?
        if requiresReady && (expected.isEmpty || expected.values.contains { $0.group != nil }) {
            validate = { lines in
                for id in ids { try validateClipCopy(id: id, lines: lines, expected: expected[id]) }
            }
        } else { validate = nil }
        return mutate(ids: ids, validate: validate) { c in
            if let row = expected[clipID(c)], !row.matchesReview(c) {
                throw StoreError(message: "Clip \(row.displayLabel()) changed. Review it again.")
            }
            return try apply(to: &c)
        }
    }
}

final class ClipRow: Identifiable {
    let record: Clip
    var revision: Int { record["revision"] as? Int ?? 0 }

    static func isRedacted(_ c: Clip) -> Bool {
        c["redacted"] as? Bool == true ||
            (c["ephemeral"] as? Bool == true && ["succeeded", "failed"].contains(clipStatus(c)))
    }
    static func usable(_ c: Clip) -> Bool {
        guard !isRedacted(c), let cmd = c["cmd"] as? String, !cmd.utf8.contains(0),
              !cmd.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return false }
        let expiration = (c["expires_at"] as? NSNumber)?.doubleValue ?? 0
        return expiration <= 0 || expiration > Date().timeIntervalSince1970
    }
    func matchesReview(_ c: Clip) -> Bool {
        guard clipID(c) == id, (c["revision"] as? Int ?? 0) == revision,
              (c["archived"] as? Bool ?? false) == archived,
              (c["cwd"] as? String) == cwd, (c["project"] as? String ?? "") == project,
              (c["group"] as? String) == (record["group"] as? String) else { return false }
        return (c["cmd"] as? String ?? "").utf8.elementsEqual((record["cmd"] as? String ?? "").utf8)
    }
    let redacted: Bool
    let validCommand: Bool
    var available: Bool { validCommand && !redacted && !expired && (!expiration.isFinite || expiration > Date().timeIntervalSince1970) }
    var pending: Bool { !archived && !copied && available }
    let canonicalCWD: String
    let expiration: Double
    let expired: Bool
    let id: Int
    let key: String?
    let displayID: Int
    let period: String?
    let machine: String?
    let cmd: String
    let displayCmd: String
    let lineCount: Int
    let project: String
    let note: String
    let ts: Double
    let activityTS: Double
    let copies: Int
    let cwd: String?
    let worktree: String?
    let branch: String?
    let agent: String
    let group: String?
    let status: String
    let archived: Bool
    let tty: String?
    let herdrPane: String?
    let hcTerminal: String?
    let hcSpace: String?
    let hcTab: String?
    let hcSpaceName: String?
    let sessionID: String?
    // Detached Codex tools can leave only a thread ID. The CLI/app resolves
    // these on the worker, including clips queued before origin recovery.
    var canFocusHerdr: Bool {
        machine != nil || herdrPane != nil || hcTerminal != nil || hcSpace != nil ||
            (tty == nil && agent == "codex" && sessionID != nil)
    }
    var canJump: Bool { canFocusHerdr || tty != nil }
    let risk: RiskLevel
    let riskReason: String?
    let sensitive: Bool
    let controlChars: Bool
    let searchText: String
    var copied: Bool { status != "queued" }
    var statusColor: Color { status == "failed" ? .red : status == "succeeded" ? .green : status == "queued" ? .accentColor : .secondary }
    var context: String {
        [cwd, branch.map { "branch \($0)" }].compactMap { $0 }.filter { !$0.isEmpty }.joined(separator: " · ")
    }
    var toastNote: String { [context, note].filter { !$0.isEmpty }.joined(separator: "\n") }
    var shortID: String? { formatShortID(displayID: displayID, period: period) }
    func displayLabel(currentPeriod cur: String = currentPeriod()) -> String {
        machineLabel(machine, formatClipLabel(displayID: displayID, period: period, currentPeriod: cur))
    }

    init(_ c: Clip, canonicalCWD: String? = nil, now: Double = Date().timeIntervalSince1970, previous: ClipRow? = nil) {
        record = c
        self.canonicalCWD = canonicalCWD ?? (clipMachine(c) != nil ? c["cwd"] as? String ?? "" : realPath(c["cwd"] as? String ?? ""))
        id = clipID(c)
        key = c["key"] as? String
        displayID = clipDisplayID(c)
        period = clipPeriod(c)
        machine = clipMachine(c)
        let expiresAt = (c["expires_at"] as? NSNumber)?.doubleValue
        expiration = expiresAt.flatMap { $0 > 0 ? $0 : nil } ?? .infinity
        expired = now >= expiration
        redacted = ClipRow.isRedacted(c)
        let raw = (c["cmd"] as? String) ?? ""
        validCommand = !raw.utf8.contains(0) && !raw.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        cmd = expired || redacted ? "[redacted]" : raw
        let reuse = previous?.cmd.utf8.elementsEqual(cmd.utf8) == true ? previous : nil
        displayCmd = reuse?.displayCmd ?? displayCommand(cmd)
        lineCount = reuse?.lineCount ?? (cmd.isEmpty ? 0 : cmd.components(separatedBy: "\n").count)
        project = (c["project"] as? String) ?? ""
        note = expired || redacted ? "" : ((c["note"] as? String) ?? "")
        ts = (c["ts"] as? NSNumber)?.doubleValue ?? 0
        activityTS = clipActivityTS(c)
        copies = copyCount(c)
        cwd = c["cwd"] as? String
        worktree = c["worktree"] as? String
        branch = c["branch"] as? String
        agent = (c["agent"] as? String) ?? "unknown"
        group = (c["group"] as? String).flatMap { $0.isEmpty ? nil : $0 }
        status = clipStatus(c)
        archived = (c["archived"] as? Bool) == true
        tty = c["tty"] as? String
        herdrPane = (c["herdr_pane"] as? String).flatMap { $0.isEmpty ? nil : $0 }
        hcTerminal = (c["hc_terminal"] as? String).flatMap { $0.isEmpty ? nil : $0 }
        hcSpace = (c["hc_space"] as? String).flatMap { $0.isEmpty ? nil : $0 }
        hcTab = (c["hc_tab"] as? String).flatMap { $0.isEmpty ? nil : $0 }
        hcSpaceName = (c["hc_space_name"] as? String).flatMap { $0.isEmpty ? nil : $0 }
        sessionID = (c["session_id"] as? String).flatMap { $0.isEmpty ? nil : $0 }
        if let reuse {
            risk = reuse.risk
            riskReason = reuse.riskReason
            sensitive = reuse.sensitive
            controlChars = reuse.controlChars
            searchText = reuse.searchText
            return
        }
        let safety = analyzeCommand(cmd)
        risk = safety.risk
        riskReason = safety.reason
        sensitive = safety.sensitive || ((c["sensitive"] as? Bool) == true)
        controlChars = safety.controlChars
        let short = formatShortID(displayID: displayID, period: period)
        searchText = [cmd, note, project, cwd ?? "", branch ?? "", agent, group ?? "", period ?? "", short ?? "", machine ?? ""]
            .filter { !$0.isEmpty }
            .joined(separator: " ")
            .lowercased()
    }

    /// A successful optimistic edit and its durable record can differ in event
    /// timestamps. Compare on the worker before asking SwiftUI to rebuild again.
    func matchesPresentation(of other: ClipRow) -> Bool {
        if self === other { return true }
        guard id == other.id, revision == other.revision, status == other.status,
              archived == other.archived, copies == other.copies, expired == other.expired,
              machine == other.machine, redacted == other.redacted, sensitive == other.sensitive,
              canonicalCWD == other.canonicalCWD, project == other.project,
              note == other.note, group == other.group, agent == other.agent,
              branch == other.branch, worktree == other.worktree,
              hcTerminal == other.hcTerminal, hcSpace == other.hcSpace,
              cmd.utf8.elementsEqual(other.cmd.utf8) else { return false }
        var left = record
        var right = other.record
        for key in ["history", "copies", "updated_at", "completed_at", "peer"] {
            left.removeValue(forKey: key)
            right.removeValue(forKey: key)
        }
        return NSDictionary(dictionary: left).isEqual(to: right)
    }

    func age(relativeTo now: Double) -> String {
        let s = max(0, now - ts)
        if s < 60 { return "now" }
        if s < 3600 { return "\(Int(s / 60))m" }
        if s < 86400 { return "\(Int(s / 3600))h" }
        return "\(Int(s / 86400))d"
    }

    var age: String { age(relativeTo: Date().timeIntervalSince1970) }
}

/// Multi-token fuzzy scorer (parity with `pick.rs`): every token must match either as a contiguous
/// substring (score 2) or ordered subsequence (score 1).
func fuzzyMatchScore(haystack: String, tokens: [String]) -> Int? {
    var total = 0
    for token in tokens {
        if haystack.contains(token) {
            total += 2
            continue
        }
        var idx = haystack.startIndex
        var matched = true
        for ch in token {
            guard let found = haystack[idx...].firstIndex(of: ch) else {
                matched = false
                break
            }
            idx = haystack.index(after: found)
        }
        guard matched else { return nil }
        total += 1
    }
    return total
}

struct GroupKey: Hashable {
    let machine: String?
    let project: String
    let group: String
    let cwd: String
}

/// Precomputes the earliest unfinished step per (project, group, normalized cwd) in O(N).
final class GroupIndex {
    private var earliest: [GroupKey: ClipRow] = [:]

    init(_ rows: [ClipRow]) {
        for row in rows {
            guard !row.archived, let group = row.group, row.status != "succeeded" else { continue }
            let key = GroupKey(machine: row.machine, project: row.project, group: group, cwd: row.canonicalCWD)
            if let existing = earliest[key] {
                if row.id < existing.id { earliest[key] = row }
            } else {
                earliest[key] = row
            }
        }
    }

    func blocker(for row: ClipRow) -> ClipRow? {
        guard let group = row.group else { return nil }
        let key = GroupKey(machine: row.machine, project: row.project, group: group, cwd: row.canonicalCWD)
        guard let first = earliest[key], first.id < row.id else { return nil }
        return first
    }

    func nextStep(for row: ClipRow) -> ClipRow? {
        guard let group = row.group else { return nil }
        let key = GroupKey(machine: row.machine, project: row.project, group: group, cwd: row.canonicalCWD)
        return earliest[key]
    }
}

/// Group order is scoped to the exact working directory, matching the CLI.
func groupBlocker(for row: ClipRow, in rows: [ClipRow]) -> ClipRow? {
    GroupIndex(rows).blocker(for: row)
}

/// IDs of queued clips not blocked by an earlier unfinished group step.
func readyPendingIDs(in rows: [ClipRow]) -> Set<Int> {
    let index = GroupIndex(rows)
    return Set(rows.filter { $0.pending && index.blocker(for: $0) == nil }.map(\.id))
}

// Advisory only. Clipboard managers decide whether to honor these types.
let concealedType = NSPasteboard.PasteboardType("org.nspasteboard.ConcealedType")
let transientType = NSPasteboard.PasteboardType("org.nspasteboard.TransientType")

func writeClipboardText(_ text: String, to pasteboard: NSPasteboard, concealed: Bool = false) -> Bool {
    if concealed {
        let item = NSPasteboardItem()
        guard item.setString(text, forType: .string),
              item.setData(Data(), forType: concealedType),
              item.setData(Data(), forType: transientType) else { return false }
        pasteboard.clearContents()
        return pasteboard.writeObjects([item])
    }
    pasteboard.clearContents()
    return pasteboard.setString(text, forType: .string)
}

struct ClipSnapshot {
    /// Every loaded clip, including the ones the active window hides.
    let loaded: [ClipRow]
    let hiddenIDs: Set<Int>
    let hidden: [ClipRow]
    /// Displayed clips, with archived ones when they are loaded.
    let allRows: [ClipRow]
    let rows: [ClipRow]
    // Lookup, group order and readiness cover hidden clips too.
    let byID: [Int: ClipRow]
    let groups: GroupIndex
    let ready: Set<Int>
    // Displayed clips only.
    let pendingByProject: [String: Int]
    let pendingTotal: Int
    let projectCounts: [String: Int]

    init(_ loaded: [ClipRow], hiddenIDs: Set<Int> = []) {
        var active: [ClipRow] = []
        active.reserveCapacity(loaded.count)
        var byID: [Int: ClipRow] = [:]
        byID.reserveCapacity(loaded.count)
        for row in loaded where !row.archived {
            active.append(row)
            if byID[row.id] == nil { byID[row.id] = row }
        }
        let index = GroupIndex(active)
        let hides = { (row: ClipRow) in !row.archived && hiddenIDs.contains(row.id) }
        let rows = hiddenIDs.isEmpty ? active : active.filter { !hides($0) }
        var ready: Set<Int> = []
        for row in active where row.pending && index.blocker(for: row) == nil { ready.insert(row.id) }
        var pendingByProject: [String: Int] = [:]
        var projectCounts: [String: Int] = [:]
        for row in rows {
            projectCounts[row.project, default: 0] += 1
            if ready.contains(row.id) { pendingByProject[row.project, default: 0] += 1 }
        }
        self.init(loaded: loaded, hiddenIDs: hiddenIDs, hidden: hiddenIDs.isEmpty ? [] : active.filter(hides),
                  allRows: hiddenIDs.isEmpty ? loaded : loaded.filter { !hides($0) }, rows: rows,
                  byID: byID, groups: index, ready: ready, pendingByProject: pendingByProject,
                  pendingTotal: pendingByProject.values.reduce(0, +), projectCounts: projectCounts)
    }

    private init(loaded: [ClipRow], hiddenIDs: Set<Int>, hidden: [ClipRow], allRows: [ClipRow], rows: [ClipRow],
                 byID: [Int: ClipRow], groups: GroupIndex, ready: Set<Int>,
                 pendingByProject: [String: Int], pendingTotal: Int, projectCounts: [String: Int]) {
        self.loaded = loaded
        self.hiddenIDs = hiddenIDs
        self.hidden = hidden
        self.allRows = allRows
        self.rows = rows
        self.byID = byID
        self.groups = groups
        self.ready = ready
        self.pendingByProject = pendingByProject
        self.pendingTotal = pendingTotal
        self.projectCounts = projectCounts
    }

    /// Fast update for an optimistic copy of one displayed clip: copying never alters
    /// GroupIndex, which depends only on archived and succeeded.
    func updatingCopiedRow(_ next: ClipRow, from previous: ClipRow) -> ClipSnapshot? {
        guard !previous.archived, !next.archived, previous.id == next.id, !hiddenIDs.contains(next.id),
              previous.project == next.project, previous.group == next.group else { return nil }
        func replacing(_ list: [ClipRow]) -> [ClipRow]? {
            guard let i = list.firstIndex(where: { $0.id == next.id }) else { return nil }
            var copy = list
            copy[i] = next
            return copy
        }
        guard let nextLoaded = replacing(loaded), let nextAll = replacing(allRows),
              let nextRows = replacing(rows) else { return nil }
        var nextByID = byID
        nextByID[next.id] = next
        var nextReady = ready
        var nextPendingByProject = pendingByProject
        var nextPendingTotal = pendingTotal
        if previous.pending && !next.pending && nextReady.remove(next.id) != nil {
            nextPendingTotal = max(0, nextPendingTotal - 1)
            let cur = nextPendingByProject[next.project] ?? 0
            if cur <= 1 { nextPendingByProject.removeValue(forKey: next.project) }
            else { nextPendingByProject[next.project] = cur - 1 }
        }
        return ClipSnapshot(
            loaded: nextLoaded, hiddenIDs: hiddenIDs, hidden: hidden, allRows: nextAll, rows: nextRows,
            byID: nextByID, groups: groups, ready: nextReady, pendingByProject: nextPendingByProject,
            pendingTotal: nextPendingTotal, projectCounts: projectCounts
        )
    }
}

/// Decides which clips are news after a store change. Readiness covers clips the active window
/// hides, so changing what is displayed never announces old clips.
struct ToastArrivals {
    private var ready: Set<Int> = []
    private var hiddenActivity: [Int: Double] = [:]

    mutating func update(_ snapshot: ClipSnapshot) -> Set<Int> {
        // An agent queueing a hidden clip again makes it active, and that is news.
        let revived = hiddenActivity.filter { id, last in
            snapshot.ready.contains(id) && snapshot.byID[id].map { $0.activityTS > last } == true
        }
        let news = snapshot.ready.subtracting(ready).union(revived.keys)
        ready = snapshot.ready
        hiddenActivity = [:]
        for row in snapshot.hidden where ready.contains(row.id) { hiddenActivity[row.id] = row.activityTS }
        return news
    }
}

/// Main-thread snapshot and ordered writer. A snapshot started before a newer edit
/// can never overwrite that edit's optimistic state.
final class AppStore {
    private let writeClipboard: (String, Bool) -> Bool
    convenience init(pasteboard: NSPasteboard = .general) {
        self.init { writeClipboardText($0, to: pasteboard, concealed: $1) }
    }

    init(writeClipboard: @escaping (String, Bool) -> Bool) {
        self.writeClipboard = writeClipboard
    }

    private let disk = ClipStore()
    private let sidebar = HerdrSidebar()
    private var sidebarDirty = false // accessed only on queue
    let queue = DispatchQueue(label: "agent-clip.store", qos: .userInitiated)
    private var generation = 0
    private var publishedGeneration = -1
    private var reading = false
    private var readAgain = false
    private var includedArchived = false
    private(set) var includedOlder = false
    private(set) var activeWindowDays = 0
    var hiddenOlderCount: Int { snapshot.hiddenIDs.count }
    private var persistedUndo: [Int: ClipRow] = [:] // accessed only on queue
    private var undoRows: [Int: ClipRow] = [:]
    var undoIDs: Set<Int> { Set(undoRows.keys) }
    private var expiryRefresh: DispatchWorkItem?
    private(set) var snapshot = ClipSnapshot([])
    private var diskSnapshot = ClipSnapshot([]) // accessed only on queue
    var rows: [ClipRow] { snapshot.rows }
    var allRows: [ClipRow] { snapshot.allRows }
    var groups: GroupIndex { snapshot.groups }
    private(set) var waiters: [Int: WaiterInfo] = [:]
    var onChange: ((_ confirmingCopy: Bool) -> Void)?
    /// The snapshot now holds everything that was on disk when `refresh` was last called.
    var onRefreshed: (() -> Void)?

    private func install(_ value: ClipSnapshot, confirmingCopy: Bool = false) {
        snapshot = value
        onChange?(confirmingCopy)
    }

    // A TTL or recency window can elapse without any filesystem activity. Re-arm a single
    // wall-clock deadline after each refresh, including waiter-only refreshes.
    private func scheduleRefresh(at deadline: Double) {
        expiryRefresh?.cancel()
        expiryRefresh = nil
        guard deadline.isFinite else { return }
        let work = DispatchWorkItem { [weak self] in self?.refresh() }
        expiryRefresh = work
        let delay = min(86_400, max(0.01, deadline - Date().timeIntervalSince1970))
        DispatchQueue.main.asyncAfter(wallDeadline: .now() + delay, execute: work)
    }

    func showArchived(_ show: Bool) {
        guard show != includedArchived else { return }
        includedArchived = show
        generation &+= 1
        refresh()
    }

    func showOlder(_ show: Bool) {
        guard show != includedOlder else { return }
        includedOlder = show
        generation &+= 1
        refresh()
    }

    func setActiveWindowDays(_ days: Int) {
        let clamped = max(0, days)
        guard clamped != activeWindowDays else { return }
        activeWindowDays = clamped
        generation &+= 1
        refresh()
    }

    func refresh() {
        dispatchPrecondition(condition: .onQueue(.main))
        guard !reading else { readAgain = true; return }
        reading = true
        let version = generation
        let archived = includedArchived
        let older = includedOlder
        let windowDays = activeWindowDays
        let displayed = snapshot
        queue.async {
            let sequence = Int64(Date().timeIntervalSince1970 * 1000)
            let waiters = loadActiveWaiters()
            let hitExpiry = self.disk.nextExpiry <= Date().timeIntervalSince1970
            let changed = self.disk.refresh(includeArchived: archived)
            let older = olderClips(self.disk.rows, days: older ? 0 : windowDays, pinned: Set(waiters.keys),
                                   now: Date().timeIntervalSince1970)
            if self.sidebarDirty || (changed && hitExpiry) {
                self.sidebarDirty = false
                self.sidebar.submit(self.disk.rows, sequence: sequence)
            }
            if changed || older.ids != self.diskSnapshot.hiddenIDs {
                self.diskSnapshot = ClipSnapshot(self.disk.allRows, hiddenIDs: older.ids)
            }
            let snapshot = self.diskSnapshot
            let nextWaiter = waiters.values.map(\.deadlineAt).filter { $0 > 0 }.min() ?? .infinity
            let retry = Date().timeIntervalSince1970 + 1
            let expiryDeadline = hitExpiry && !changed ? retry : self.disk.nextExpiry
            let deadline = min(nextWaiter, expiryDeadline, older.next)
            let undo = self.persistedUndo
            let sameRows = displayed.hiddenIDs == snapshot.hiddenIDs
                && displayed.allRows.elementsEqual(snapshot.allRows) { $0.matchesPresentation(of: $1) }
            DispatchQueue.main.async {
                self.reading = false
                if version == self.generation { self.scheduleRefresh(at: deadline) }
                let repeatRead = self.readAgain
                self.readAgain = false
                if version == self.generation && (changed || self.publishedGeneration != version || self.waiters != waiters || self.snapshot.hiddenIDs != snapshot.hiddenIDs) {
                    let redraw = self.publishedGeneration < 0 || !sameRows || self.waiters != waiters || self.undoIDs != Set(undo.keys)
                    self.publishedGeneration = version
                    self.waiters = waiters
                    self.undoRows = undo
                    self.snapshot = snapshot
                    if redraw { self.onChange?(false) }
                }
                if repeatRead { self.refresh() } else { self.onRefreshed?() }
            }
        }
    }

    @discardableResult
    func perform(_ edit: ClipEdit, ids: Set<Int>, undo: Bool = false, reviewed: ClipRow? = nil) -> Bool {
        dispatchPrecondition(condition: .onQueue(.main))
        guard !ids.isEmpty else { return false }
        // Capture the immutable rows before applying optimistic edits. An archive
        // may have disappeared from the active snapshot by the time Undo is clicked.
        let expected: [Int: ClipRow]
        if undo {
            expected = undoRows
        } else if ids.count == 1, let id = ids.first, let row = snapshot.byID[id] {
            expected = [id: row]
        } else {
            expected = Dictionary(snapshot.loaded.lazy.filter { ids.contains($0.id) }
                .map { ($0.id, $0) }, uniquingKeysWith: { first, _ in first })
        }
        guard expected.count == ids.count,
              reviewed.map({ row in expected[row.id].map { row === $0 || row.matchesReview($0.record) } == true }) ?? true else {
            reportStoreError(StoreError(message: "The selected command changed. Review it again."))
            return false
        }
        for row in expected.values {
            if edit.requiresReady && (row.archived || !row.available || groups.blocker(for: row) != nil) {
                reportStoreError(StoreError(message: "Clip \(row.displayLabel()) is unavailable or waiting for another step."))
                return false
            }
            if case .status("queued") = edit, !row.available {
                reportStoreError(StoreError(message: "Clip \(row.displayLabel()) needs a replacement command."))
                return false
            }
        }
        var changed: [Int: ClipRow] = [:]
        let nextSnapshot: ClipSnapshot
        if case .copy(let original) = edit, let cur = expected[original.id] {
            var c = cur.record
            if (try? edit.apply(to: &c)) == true {
                let next = ClipRow(c, canonicalCWD: cur.canonicalCWD, previous: cur)
                changed[cur.id] = next
                nextSnapshot = snapshot.updatingCopiedRow(next, from: cur)
                    ?? ClipSnapshot(snapshot.loaded.map { $0.id == cur.id ? next : $0 },
                                    hiddenIDs: snapshot.hiddenIDs.subtracting([cur.id]))
            } else {
                nextSnapshot = snapshot
            }
        } else {
            let projected = snapshot.loaded.map { row -> ClipRow in
                guard let original = expected[row.id], original === row || original.matchesReview(row.record) else { return row }
                var c = row.record
                guard (try? edit.apply(to: &c)) == true else { return row }
                let next = ClipRow(c, canonicalCWD: row.canonicalCWD, previous: row)
                changed[row.id] = next
                return next
            }
            nextSnapshot = ClipSnapshot(projected, hiddenIDs: snapshot.hiddenIDs.subtracting(changed.keys))
        }
        generation &+= 1
        let archived = changed
        if case .archive = edit, !archived.isEmpty { undoRows = archived }
        if undo { undoRows = [:] }
        queue.async {
            let written = edit.persist(ids, expected: expected)
            if !written.isEmpty { self.sidebarDirty = true }
            if case .archive = edit, !written.isEmpty { self.persistedUndo = archived }
            if undo { self.persistedUndo = [:] }
        }
        let confirmingCopy: Bool
        if case .copy = edit { confirmingCopy = true } else { confirmingCopy = false }
        if case .copy(let row) = edit, changed[row.id]?.status == row.status {
            snapshot = nextSnapshot
        } else {
            install(nextSnapshot, confirmingCopy: confirmingCopy)
        }
        refresh()
        return true
    }

    func row(for id: Int) -> ClipRow? { snapshot.byID[id] }
    func row(forKey key: String) -> ClipRow? { snapshot.loaded.last { $0.key == key && !$0.archived } }

    func undoArchive() { perform(.restore, ids: undoIDs, undo: true) }

    @discardableResult
    func copy(_ id: Int, withCD: Bool = false, activeDir: String? = nil, reviewed: ClipRow? = nil) -> String? {
        guard let row = snapshot.byID[id], row.available,
              reviewed == nil || reviewed === row || reviewed?.matchesReview(row.record) == true else {
            let label = reviewed?.displayLabel() ?? snapshot.byID[id]?.displayLabel() ?? "@\(id)"
            reportStoreError(StoreError(message: "Clip \(label) is unavailable or expired."))
            return nil
        }
        if let blocker = groups.blocker(for: row) {
            reportStoreError(StoreError(message: "Finish or archive \(blocker.displayLabel()) before copying this group step."))
            return nil
        }
        let payload = withCD && (row.machine != nil || row.canonicalCWD != activeDir)
            ? wrapWithCD(row.cmd, clipCwd: row.cwd, activeDir: nil) : row.cmd
        let concealed = row.sensitive || row.record["ephemeral"] as? Bool == true
        guard writeClipboard(payload, concealed) else {
            reportStoreError(StoreError(message: "Could not write the command to the clipboard."))
            return nil
        }
        perform(.copy(row), ids: [id], reviewed: row)
        return payload
    }
}

// MARK: - Global hotkeys (Carbon: no Accessibility permission needed)

var hotKeyHandlers: [UInt32: () -> Void] = [:]
var hotKeyRefs: [EventHotKeyRef?] = []

@discardableResult
func registerHotKey(id: UInt32, keyCode: Int, modifiers: Int, handler: @escaping () -> Void) -> OSStatus {
    if hotKeyHandlers.isEmpty {
        var spec = EventTypeSpec(eventClass: OSType(kEventClassKeyboard), eventKind: UInt32(kEventHotKeyPressed))
        InstallEventHandler(GetApplicationEventTarget(), { _, event, _ in
            var hk = EventHotKeyID()
            GetEventParameter(event, EventParamName(kEventParamDirectObject), EventParamType(typeEventHotKeyID),
                              nil, MemoryLayout<EventHotKeyID>.size, nil, &hk)
            hotKeyHandlers[hk.id]?()
            return noErr
        }, 1, &spec, nil, nil)
    }
    hotKeyHandlers[id] = handler
    var ref: EventHotKeyRef?
    let status = RegisterEventHotKey(UInt32(keyCode), UInt32(modifiers), EventHotKeyID(signature: OSType(0x4143_4C50), id: id),
                                     GetApplicationEventTarget(), 0, &ref)
    if status == noErr { hotKeyRefs.append(ref) }
    return status
}

// MARK: - Floating panels

final class FloatingPanel: NSPanel {
    var focusable = false
    override var canBecomeKey: Bool { focusable }
    override var canBecomeMain: Bool { false }

    init(focusable: Bool) {
        super.init(contentRect: .zero, styleMask: [.borderless, .nonactivatingPanel], backing: .buffered, defer: false)
        self.focusable = focusable
        isFloatingPanel = true
        becomesKeyOnlyIfNeeded = !focusable
        level = .statusBar
        backgroundColor = .clear
        isOpaque = false
        hasShadow = true
        hidesOnDeactivate = false
        collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .transient]
    }
}

final class PickerWindow: NSWindow {
    init() {
        super.init(
            contentRect: NSRect(x: 0, y: 0, width: 660, height: 500),
            styleMask: [.titled, .closable, .resizable],
            backing: .buffered,
            defer: false
        )
        title = "Agent Clip"
        isMovableByWindowBackground = true
        isReleasedWhenClosed = false
        hidesOnDeactivate = false
        level = .floating
        minSize = NSSize(width: 520, height: 360)
        collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary]
    }
}

/// Lets the first click land on a panel that belongs to a background app, and reports hover even
/// though this app is never active (SwiftUI's onHover only fires in the active app).
final class ClickThroughHostingView<V: View>: NSHostingView<V> {
    var onHover: ((Bool) -> Void)? { didSet { updateTrackingAreas() } }
    private var hoverArea: NSTrackingArea?

    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        if let hoverArea { removeTrackingArea(hoverArea) }
        hoverArea = nil
        guard onHover != nil else { return }
        let area = NSTrackingArea(rect: .zero, options: [.mouseEnteredAndExited, .activeAlways, .inVisibleRect],
                                  owner: self)
        addTrackingArea(area)
        hoverArea = area
    }

    override func mouseEntered(with event: NSEvent) {
        super.mouseEntered(with: event)
        if event.trackingArea === hoverArea { onHover?(true) }
    }

    override func mouseExited(with event: NSEvent) {
        super.mouseExited(with: event)
        if event.trackingArea === hoverArea { onHover?(false) }
    }
}

func screenWithMouse() -> NSScreen? {
    let screens = NSScreen.screens
    let p = NSEvent.mouseLocation
    return screens.first { NSMouseInRect(p, $0.frame, false) } ?? NSScreen.main ?? screens.first
}

// MARK: - Picker (⌘⇧C)

struct IndexedClipRow: Identifiable {
    let index: Int
    let row: ClipRow
    var id: Int { row.id }
}

final class PickerModel: ObservableObject {
    private var batching = false
    private func notify() {
        if !batching { objectWillChange.send() }
    }
    func batch(_ body: () -> Void) {
        if batching {
            body()
            return
        }
        batching = true
        objectWillChange.send()
        body()
        batching = false
    }

    var query = "" {
        willSet { if newValue != query { notify() } }
        didSet {
            guard query != oldValue else { return }
            let outer = batching
            batching = true
            refilter()
            batching = outer
        }
    }
    var selection = 0 {
        willSet { if newValue != selection { notify() } }
    }
    var previewID: Int? {
        willSet { if newValue != previewID { notify() } }
    }
    var canUndoArchive = false {
        willSet { if newValue != canUndoArchive { notify() } }
    }
    var showArchived = false {
        willSet { if newValue != showArchived { notify() } }
    }
    var showOlder = false {
        willSet { if newValue != showOlder { notify() } }
    }
    var activeWindowDays = 0 {
        willSet { if newValue != activeWindowDays { notify() } }
    }
    var hiddenOlderCount = 0 {
        willSet { if newValue != hiddenOlderCount { notify() } }
    }
    var focusNonce = 0 {
        willSet { if newValue != focusNonce { notify() } }
    }
    /// Project being shown; nil means all projects.
    var scope: String? {
        willSet { if newValue != scope { notify() } }
        didSet {
            guard scope != oldValue else { return }
            let outer = batching
            batching = true
            refilter()
            batching = outer
        }
    }
    /// Filtered rows for the current scope and query, recomputed only when one of those changes.
    private(set) var items: [ClipRow] = []
    private(set) var indexedItems: [IndexedClipRow] = []
    /// Home first, then projects by most recent clip, then All (nil).
    private(set) var scopes: [String?] = [nil]
    /// Project of the front terminal tab, pinned first in the tab strip.
    var home: String? {
        willSet { if newValue != home { notify() } }
        didSet {
            guard home != oldValue else { return }
            let outer = batching
            batching = true
            rebuildScopes()
            batching = outer
        }
    }
    /// Working directory of the front terminal tab, for flagging directory mismatches.
    var activeDirectory: String? {
        willSet { if newValue != activeDirectory { notify() } }
    }
    var waiters: [Int: WaiterInfo] = [:]
    var herdrState: HerdrDesktopState = .empty {
        willSet { if newValue != herdrState { notify() } }
        didSet {
            guard herdrState != oldValue else { return }
            let outer = batching
            batching = true
            rebuildOpenSpaces()
            batching = outer
        }
    }
    private(set) var openSpaceByScope: [String: (id: String, name: String)] = [:]
    private(set) var renderNow: Double = Date().timeIntervalSince1970
    private var rows: [ClipRow] = []
    /// Clips outside the active window: found by exact ID, never listed.
    private var hiddenRows: [ClipRow] = []
    private var groups = GroupIndex([])
    private(set) var pendingByProject: [String: Int] = [:]
    private(set) var pendingTotal = 0

    var selectedRow: ClipRow? { items.indices.contains(selection) ? items[selection] : nil }
    var previewRow: ClipRow? {
        previewID.flatMap { id in rows.first { $0.id == id } ?? hiddenRows.first { $0.id == id } }
    }

    func waiter(for id: Int) -> WaiterInfo? { waiters[id] }

    func herdrTarget(for row: ClipRow) -> HerdrTarget {
        herdrState.resolve(for: row)
    }

    /// The machine badge already covers clips from elsewhere, where paths can't be compared.
    func isDifferentDirectory(_ row: ClipRow) -> Bool {
        guard row.machine == nil, let active = activeDirectory, !active.isEmpty, !row.canonicalCWD.isEmpty else { return false }
        return row.canonicalCWD != active
    }

    func blocker(for row: ClipRow) -> ClipRow? { groups.blocker(for: row) }

    func nextStep(for row: ClipRow) -> ClipRow? { groups.nextStep(for: row) }

    func togglePreview() {
        previewID = previewID == nil ? selectedRow?.id : nil
    }

    func pending(_ scope: String?) -> Int {
        scope.map { pendingByProject[$0] ?? 0 } ?? pendingTotal
    }

    func step(_ delta: Int) {
        let all = scopes
        let i = all.firstIndex(of: scope) ?? 0
        scope = all[(i + delta + all.count) % all.count]
    }

    private(set) var activePeriod: String = currentPeriod()

    /// Newest first, with actively waited-on clips pinned to the top.
    func load(_ newest: [ClipRow], waiters activeWaiters: [Int: WaiterInfo] = [:],
              hidden: [ClipRow] = [],
              groups precomputedGroups: GroupIndex? = nil,
              pendingByProject precomputedPending: [String: Int]? = nil,
              pendingTotal precomputedTotal: Int? = nil) {
        batch {
            renderNow = Date().timeIntervalSince1970
            activePeriod = currentPeriod()
            let selectedID = selectedRow?.id
            let oldSelection = selection
            waiters = activeWaiters
            hiddenRows = hidden
            if activeWaiters.isEmpty {
                rows = newest
            } else {
                let waiting = newest.filter { activeWaiters[$0.id] != nil }
                let rest = newest.filter { activeWaiters[$0.id] == nil }
                rows = waiting + rest
            }
            if let precomputedGroups, let precomputedPending, let precomputedTotal {
                groups = precomputedGroups
                pendingByProject = precomputedPending
                pendingTotal = precomputedTotal
            } else {
                groups = GroupIndex((rows + hiddenRows).filter { !$0.archived })
                pendingByProject = [:]
                for r in rows where r.pending && groups.blocker(for: r) == nil {
                    pendingByProject[r.project, default: 0] += 1
                }
                pendingTotal = pendingByProject.values.reduce(0, +)
            }
            rebuildScopes()
            refilter()
            // Keep the command selected while a new clip is inserted above it.
            selection = selectedID.flatMap { id in items.firstIndex { $0.id == id } }
                ?? min(oldSelection, max(items.count - 1, 0))
            if previewRow == nil { previewID = nil }
        }
    }

    private func rebuildScopes() {
        var names: [String] = home.map { [$0] } ?? []
        var seen = Set(names)
        for r in rows where seen.insert(r.project).inserted { names.append(r.project) }
        // Stay on the current tab after its last clip leaves. Moving to another project here
        // would aim the next shortcut at a command the user never selected.
        if let current = scope, seen.insert(current).inserted {
            let position = max(scopes.firstIndex(of: current) ?? names.count, home == nil ? 0 : 1)
            names.insert(current, at: min(position, names.count))
        }
        scopes = names.map { Optional($0) } + [nil]
        rebuildOpenSpaces()
    }

    private func rebuildOpenSpaces() {
        guard herdrState.available else {
            openSpaceByScope = [:]
            return
        }
        var map: [String: (id: String, name: String)] = [:]
        for scope in scopes {
            guard let name = scope, let sp = herdrState.openSpace(forProject: name) else { continue }
            map[name] = (sp.id, sp.name)
        }
        openSpaceByScope = map
    }

    private func setItems(_ next: [ClipRow]) {
        items = next
        indexedItems = next.enumerated().map { IndexedClipRow(index: $0.offset, row: $0.element) }
        selection = 0
    }

    /// IDs name one command, so they also find clips outside the active window.
    private func exact(_ match: (ClipRow) -> Bool) -> [ClipRow] {
        rows.filter(match) + hiddenRows.filter(match)
    }

    private func refilter() {
        let q = query.trimmingCharacters(in: .whitespaces)
        // Typing 34, #34, 2612-34, 2026-11#34, or @2055 jumps straight to matching clip(s), in any project.
        if q.hasPrefix("@"), let cid = Int(q.dropFirst()) {
            let hits = exact { $0.id == cid }
            if !hits.isEmpty { setItems(hits); return }
        }
        if let sep = q.firstIndex(where: { $0 == "#" || $0 == "/" }), sep != q.startIndex,
           let period = parsePeriodPrefix(String(q[..<sep])),
           let num = Int(String(q[q.index(after: sep)...])) {
            let hits = exact { $0.displayID == num && $0.period == period }
            if !hits.isEmpty { setItems(hits); return }
        }
        if let sep = q.firstIndex(of: "#"), sep != q.startIndex {
            let rest = String(q[q.index(after: sep)...])
            let hits = exact { $0.machine == String(q[..<sep]) && (String($0.displayID) == rest || $0.shortID == rest) }
            if !hits.isEmpty { setItems(hits); return }
        }
        if let dash = q.lastIndex(of: "-"), dash != q.startIndex,
           let period = parsePeriodPrefix(String(q[..<dash])),
           let num = Int(String(q[q.index(after: dash)...])), num > 0 {
            let hits = exact { $0.displayID == num && $0.period == period }
            if !hits.isEmpty { setItems(hits); return }
        }
        if let num = Int(q.hasPrefix("#") ? String(q.dropFirst()) : q) {
            let byDisplay = exact { $0.displayID == num }
            if !byDisplay.isEmpty {
                setItems(byDisplay.sorted { a, b in
                    if a.archived != b.archived { return !a.archived }
                    return a.id > b.id
                })
                return
            }
            let byCanonical = exact { $0.id == num }
            if !byCanonical.isEmpty {
                setItems(byCanonical)
                return
            }
        }
        if q.isEmpty {
            var out: [ClipRow] = []
            out.reserveCapacity(min(200, rows.count))
            for r in rows where scope == nil || r.project == scope {
                out.append(r)
                if out.count == 200 { break }
            }
            setItems(out)
            return
        }
        let tokens = q.lowercased().split(whereSeparator: \.isWhitespace).map(String.init)
        var scored: [(row: ClipRow, score: Int, idx: Int)] = []
        for (idx, r) in rows.enumerated() where scope == nil || r.project == scope {
            if let score = fuzzyMatchScore(haystack: r.searchText, tokens: tokens) {
                scored.append((r, score, idx))
            }
        }
        scored.sort { $0.score != $1.score ? $0.score > $1.score : $0.idx < $1.idx }
        setItems(Array(scored.prefix(200).map(\.row)))
    }
}

struct RowView: View, Equatable {
    let row: ClipRow
    let index: Int
    let selected: Bool
    let showProject: Bool
    let differentDir: Bool
    let waiter: WaiterInfo?
    let activePeriod: String
    let ageText: String
    let herdrTarget: HerdrTarget

    static func == (lhs: RowView, rhs: RowView) -> Bool {
        lhs.row.id == rhs.row.id
            && lhs.row.revision == rhs.row.revision
            && lhs.row.status == rhs.row.status
            && lhs.row.archived == rhs.row.archived
            && lhs.row.copies == rhs.row.copies
            && lhs.row.expired == rhs.row.expired
            && lhs.row.note == rhs.row.note
            && lhs.row.project == rhs.row.project
            && lhs.row.displayCmd == rhs.row.displayCmd
            && lhs.index == rhs.index
            && lhs.selected == rhs.selected
            && lhs.showProject == rhs.showProject
            && lhs.differentDir == rhs.differentDir
            && lhs.waiter == rhs.waiter
            && lhs.activePeriod == rhs.activePeriod
            && lhs.ageText == rhs.ageText
            && lhs.herdrTarget == rhs.herdrTarget
    }

    private var hasHerdrStatusBadge: Bool {
        switch herdrTarget {
        case .terminalClosedSpaceOpen, .terminalAndSpaceClosed: return true
        default: return false
        }
    }

    var body: some View {
        HStack(alignment: .top, spacing: 10) {
            Text("#\(row.displayID)")
                .font(.system(size: 11, design: .monospaced))
                .foregroundStyle(.secondary)
                .frame(minWidth: 34, alignment: .trailing)
                .padding(.top, 2)
                .help("\(row.shortID ?? "#\(row.displayID)") · Stored @\(row.id)")
            VStack(alignment: .leading, spacing: 3) {
                Text(row.displayCmd)
                    .font(.system(size: 13, design: .monospaced))
                    .lineLimit(3)
                    .frame(maxWidth: .infinity, alignment: .leading)
                if !row.context.isEmpty || row.machine != nil || waiter != nil || row.risk != .none || row.sensitive || differentDir || hasHerdrStatusBadge {
                    HStack(spacing: 5) {
                        if let waiter {
                            Text("⏳ \(waiter.label)")
                                .font(.system(size: 9, weight: .semibold))
                                .padding(.horizontal, 5)
                                .padding(.vertical, 1)
                                .foregroundStyle(.white)
                                .background(Capsule().fill(Color.indigo))
                        }
                        if let machine = row.machine {
                            Text("on \(machine)")
                                .font(.system(size: 9, weight: .semibold))
                                .padding(.horizontal, 4)
                                .padding(.vertical, 1)
                                .foregroundStyle(.blue)
                                .background(Capsule().fill(Color.blue.opacity(0.16)))
                                .help("Run this command on \(machine)")
                        }
                        if row.risk == .danger {
                            Text("Destructive\(row.riskReason.map { ": \($0)" } ?? "")")
                                .font(.system(size: 9, weight: .semibold))
                                .padding(.horizontal, 4)
                                .padding(.vertical, 1)
                                .foregroundStyle(.red)
                                .background(Capsule().fill(Color.red.opacity(0.16)))
                        } else if row.risk == .caution {
                            Text("Caution\(row.riskReason.map { ": \($0)" } ?? "")")
                                .font(.system(size: 9, weight: .semibold))
                                .padding(.horizontal, 4)
                                .padding(.vertical, 1)
                                .foregroundStyle(.orange)
                                .background(Capsule().fill(Color.orange.opacity(0.16)))
                        }
                        if row.sensitive {
                            Text("Secret")
                                .font(.system(size: 9, weight: .semibold))
                                .padding(.horizontal, 4)
                                .padding(.vertical, 1)
                                .foregroundStyle(.purple)
                                .background(Capsule().fill(Color.purple.opacity(0.16)))
                        }
                        if differentDir {
                            Text("Different dir")
                                .font(.system(size: 9, weight: .semibold))
                                .padding(.horizontal, 4)
                                .padding(.vertical, 1)
                                .foregroundStyle(.orange)
                                .background(Capsule().fill(Color.orange.opacity(0.16)))
                        }
                        switch herdrTarget {
                        case .terminalClosedSpaceOpen(_, let spaceName):
                            Text("Terminal closed · Space open")
                                .font(.system(size: 9, weight: .semibold))
                                .padding(.horizontal, 4)
                                .padding(.vertical, 1)
                                .foregroundStyle(.teal)
                                .background(Capsule().fill(Color.teal.opacity(0.16)))
                                .help("Origin terminal is closed — click or ⌘J to open Herdr space \"\(spaceName)\"")
                        case .terminalAndSpaceClosed(let spaceName):
                            Text("Terminal closed")
                                .font(.system(size: 9, weight: .semibold))
                                .padding(.horizontal, 4)
                                .padding(.vertical, 1)
                                .foregroundStyle(.secondary)
                                .background(Capsule().fill(Color.secondary.opacity(0.16)))
                                .help("Origin terminal and Herdr space\(spaceName.map { " \"\($0)\"" } ?? "") are closed")
                        default:
                            EmptyView()
                        }
                        if !row.context.isEmpty {
                            Text(row.context).font(.system(size: 10, design: .monospaced))
                                .foregroundStyle(.secondary).lineLimit(1).truncationMode(.middle)
                        }
                    }
                }
                HStack(spacing: 6) {
                    if row.pending { Circle().fill(Color.accentColor).frame(width: 6, height: 6) }
                    if row.archived { Text("Archived").foregroundStyle(.orange) }
                    if let period = row.period, period != activePeriod {
                        Text(row.shortID ?? period).font(.system(size: 10, design: .monospaced))
                    }
                    if showProject { Text(row.project).fontWeight(.medium) }
                    if !row.note.isEmpty { Text(row.note) }
                    Text(ageText)
                    Text(row.status.capitalized).foregroundStyle(row.statusColor)
                    if let group = row.group { Text("· \(group)") }
                    Spacer(minLength: 0)
                    if index < 9 { Text("⌘\(index + 1)").font(.system(size: 10, design: .monospaced)) }
                }
                .font(.system(size: 11))
                .foregroundStyle(.secondary)
                .lineLimit(1)
            }
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 7)
        .opacity(row.archived ? 0.72 : 1)
        .background(RoundedRectangle(cornerRadius: 8).fill(selected ? Color.accentColor.opacity(0.22) : .clear))
        .contentShape(Rectangle())
    }
}

struct ClipDetailView: View {
    @ObservedObject var model: PickerModel
    let row: ClipRow
    let onCopy: (ClipRow, Bool) -> Void
    let onAction: (ClipRow, String) -> Void
    let onJump: (ClipRow) -> Void

    var body: some View {
        let target = model.herdrTarget(for: row)
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                Button { model.previewID = nil } label: { Label("Back", systemImage: "chevron.left") }
                Text("\(row.displayLabel(currentPeriod: model.activePeriod)) · \(row.project)").font(.headline)
                Spacer()
                if row.archived { Text("Archived").foregroundStyle(.orange) }
                Text(row.status.capitalized).foregroundStyle(row.statusColor)
            }
            ScrollView([.vertical, .horizontal]) {
                VStack(alignment: .leading, spacing: 12) {
                    VStack(alignment: .leading, spacing: 4) {
                        if let short = row.shortID {
                            Text("Ref: \(short) (@\(row.id))")
                        } else {
                            Text("Stored ID: @\(row.id)")
                        }
                        if let machine = row.machine { Text("Machine: \(machine)").foregroundStyle(.blue) }
                        Text("Directory: \(row.cwd ?? "Unknown")")
                        if let worktree = row.worktree { Text("Worktree: \(worktree)") }
                        if let branch = row.branch { Text("Branch: \(branch)") }
                        Text("Agent: \(row.agent)")
                        Text("Queued: \(Date(timeIntervalSince1970: row.ts).formatted(date: .abbreviated, time: .standard))")
                        if let group = row.group { Text("Group: \(group)") }
                        if !row.note.isEmpty { Text(row.note) }
                        switch target {
                        case let .liveTerminal(_, spaceName, _, tabName, _, _, _, _, _):
                            Text("Herdr: \(spaceName) · tab \(tabName) (live)").foregroundStyle(.green)
                        case let .spaceOpen(_, spaceName):
                            Text("Herdr space: \(spaceName) (open)")
                        default:
                            EmptyView()
                        }
                    }
                    .font(.system(size: 12)).foregroundStyle(.secondary)
                    switch target {
                    case let .terminalClosedSpaceOpen(_, spaceName):
                        Text("Origin terminal is closed, but Herdr space \"\(spaceName)\" is still open.")
                            .foregroundStyle(.teal)
                    case let .terminalAndSpaceClosed(spaceName):
                        Text("Origin terminal and Herdr space\(spaceName.map { " \"\($0)\"" } ?? "") are closed.")
                            .foregroundStyle(.secondary)
                    default:
                        EmptyView()
                    }
                    if let waiter = model.waiter(for: row.id) {
                        Text("⏳ \(waiter.label) for completion.").foregroundStyle(.indigo)
                    }
                    if row.risk == .danger {
                        Text("Destructive command detected (\(row.riskReason ?? "review carefully")).").foregroundStyle(.red)
                    } else if row.risk == .caution {
                        Text("Caution: \(row.riskReason ?? "review carefully").").foregroundStyle(.orange)
                    }
                    if row.sensitive {
                        Text("Command appears to contain a secret or credential.").foregroundStyle(.purple)
                    }
                    if model.isDifferentDirectory(row) {
                        Text("Queued in a different folder than your active terminal. Use Copy + cd (⇧↩) to switch folders.").foregroundStyle(.orange)
                    }
                    if let blocker = model.blocker(for: row) {
                        Text("Waiting for \(blocker.displayLabel(currentPeriod: model.activePeriod)) to succeed or be archived.").foregroundStyle(.orange)
                    }
                    Text(row.displayCmd).font(.system(size: 13, design: .monospaced))
                        .fixedSize(horizontal: true, vertical: true)
                }
                .textSelection(.enabled)
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.bottom, 8)
            }
            HStack(spacing: 8) {
                Button("Copy") { onCopy(row, false) }.disabled(!row.available || row.archived || model.blocker(for: row) != nil)
                if row.cwd != nil {
                    Button("Copy + cd") { onCopy(row, true) }.disabled(!row.available || row.archived || model.blocker(for: row) != nil)
                }
                Button("Done") { onAction(row, "succeeded") }.disabled(!row.available || row.archived || model.blocker(for: row) != nil)
                Button("Failed") { onAction(row, "failed") }.disabled(!row.available || row.archived || model.blocker(for: row) != nil)
                Button("Requeue") { onAction(row, "queued") }.disabled(!row.available)
                Button(row.archived ? "Restore" : "Archive") { onAction(row, row.archived ? "restore" : "archive") }
                switch target {
                case .liveTerminal:
                    Button("Jump to terminal") { onJump(row) }
                case .terminalClosedSpaceOpen(_, let spaceName), .spaceOpen(_, let spaceName):
                    Button("Go to space") { onJump(row) }
                        .help("Open Herdr space \"\(spaceName)\"")
                case .terminalAndSpaceClosed:
                    Button("Terminal closed") {}.disabled(true)
                case .none:
                    if row.canJump {
                        Button("Jump") { onJump(row) }
                    }
                }
                Spacer()
                if let next = model.nextStep(for: row), next.id != row.id {
                    Button("Next step \(next.displayLabel(currentPeriod: model.activePeriod))") { model.previewID = next.id }
                }
            }
            .controlSize(.small)
        }
        .padding(14)
    }
}

struct ProjectTabs: View, Equatable {
    let scopes: [String?]
    let selectedScope: String?
    let home: String?
    let pendingByProject: [String: Int]
    let pendingTotal: Int
    let openSpaceByScope: [String: (id: String, name: String)]
    let onSelect: (String?) -> Void
    let onJumpSpace: (String, String) -> Void

    static func == (lhs: ProjectTabs, rhs: ProjectTabs) -> Bool {
        lhs.scopes == rhs.scopes
            && lhs.selectedScope == rhs.selectedScope
            && lhs.home == rhs.home
            && lhs.pendingByProject == rhs.pendingByProject
            && lhs.pendingTotal == rhs.pendingTotal
            && lhs.openSpaceByScope.count == rhs.openSpaceByScope.count
            && lhs.openSpaceByScope.allSatisfy { k, v in
                rhs.openSpaceByScope[k].map { $0.id == v.id && $0.name == v.name } == true
            }
    }

    var body: some View {
        ScrollViewReader { proxy in
            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 6) {
                    ForEach(scopes, id: \.self) { scope in
                        tab(scope)
                            .id(scope ?? allProjects)
                            .onTapGesture { onSelect(scope) }
                            .contextMenu {
                                if let scope, let space = openSpaceByScope[scope] {
                                    Button("Go to Herdr space \"\(space.name)\"") {
                                        onJumpSpace(space.id, space.name)
                                    }
                                }
                            }
                    }
                }
                .padding(.horizontal, 14)
                .padding(.bottom, 10)
            }
            .onChange(of: selectedScope) { _, s in
                withAnimation(.easeOut(duration: 0.15)) { proxy.scrollTo(s ?? allProjects, anchor: .center) }
            }
        }
    }

    func tab(_ scope: String?) -> some View {
        let selected = scope == selectedScope
        let count = scope.map { pendingByProject[$0] ?? 0 } ?? pendingTotal
        return HStack(spacing: 5) {
            if scope != nil && scope == home { Image(systemName: "terminal").font(.system(size: 10)) }
            Text(scope ?? "All").font(.system(size: 12, weight: selected ? .semibold : .regular))
            if count > 0 {
                Text("\(count)")
                    .font(.system(size: 10, weight: .semibold))
                    .padding(.horizontal, 5)
                    .padding(.vertical, 1)
                    .background(Capsule().fill(selected ? Color.white.opacity(0.25) : Color.accentColor.opacity(0.2)))
            }
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 4)
        .foregroundStyle(selected ? Color.white : Color.primary)
        .background(Capsule().fill(selected ? Color.accentColor : Color.primary.opacity(0.06)))
        .contentShape(Capsule())
    }
}

struct PickerView: View {
    @ObservedObject var model: PickerModel
    let onCopy: (ClipRow, Bool) -> Void
    let onAction: (ClipRow, String) -> Void
    let onUndo: () -> Void
    let onToggleArchived: () -> Void
    let onToggleOlder: () -> Void
    let onJump: (ClipRow) -> Void
    let onJumpSpace: (String, String) -> Void
    @FocusState private var focused: Bool

    var body: some View {
        let indexed = model.indexedItems
        VStack(spacing: 0) {
            HStack(spacing: 8) {
                Image(systemName: "doc.on.clipboard").foregroundStyle(.secondary)
                TextField("Search (fuzzy, #id, or \(periodYYMM(model.activePeriod) ?? "YYMM")-id)", text: $model.query)
                    .textFieldStyle(.plain)
                    .font(.system(size: 17))
                    .focused($focused)
                if model.activeWindowDays > 0 {
                    Button(action: onToggleOlder) {
                        Text(model.showOlder ? "Older: On" : "+ Older")
                            .font(.system(size: 11, weight: model.showOlder ? .semibold : .regular))
                            .padding(.horizontal, 7)
                            .padding(.vertical, 3)
                            .foregroundStyle(model.showOlder ? Color.white : Color.secondary)
                            .background(Capsule().fill(model.showOlder ? Color.accentColor : Color.primary.opacity(0.06)))
                    }
                    .buttonStyle(.plain)
                    .help(model.showOlder
                          ? "Hide clips older than \(model.activeWindowDays) days (⌘⇧O)"
                          : "Show clips older than \(model.activeWindowDays) days (⌘⇧O)\(model.hiddenOlderCount > 0 ? " · \(model.hiddenOlderCount) hidden" : "")")
                }
                Button(action: onToggleArchived) {
                    Text(model.showArchived ? "Archived: On" : "+ Archived")
                        .font(.system(size: 11, weight: model.showArchived ? .semibold : .regular))
                        .padding(.horizontal, 7)
                        .padding(.vertical, 3)
                        .foregroundStyle(model.showArchived ? Color.white : Color.secondary)
                        .background(Capsule().fill(model.showArchived ? Color.orange : Color.primary.opacity(0.06)))
                }
                .buttonStyle(.plain)
                .help("Toggle archived clips (⌘⇧A)")
            }
            .padding(.horizontal, 14)
            .padding(.top, 14)
            .padding(.bottom, 10)
            ProjectTabs(
                scopes: model.scopes,
                selectedScope: model.scope,
                home: model.home,
                pendingByProject: model.pendingByProject,
                pendingTotal: model.pendingTotal,
                openSpaceByScope: model.openSpaceByScope,
                onSelect: { model.scope = $0 },
                onJumpSpace: onJumpSpace
            ).equatable()
            Divider()
            Group {
                if let row = model.previewRow {
                    ClipDetailView(model: model, row: row, onCopy: onCopy, onAction: onAction, onJump: onJump)
                } else {
                    ScrollViewReader { proxy in
                        ScrollView {
                            LazyVStack(spacing: 2) {
                                if indexed.isEmpty {
                                    VStack(spacing: 8) {
                                        Text(model.query.isEmpty
                                             ? (model.activeWindowDays > 0 && !model.showOlder
                                                ? "No commands in the last \(model.activeWindowDays) days"
                                                : "No commands queued")
                                             : "No matches")
                                            .foregroundStyle(.secondary)
                                        if model.activeWindowDays > 0 && !model.showOlder && model.hiddenOlderCount > 0 {
                                            Button("Show older clips (\(model.hiddenOlderCount))") { onToggleOlder() }
                                                .controlSize(.small)
                                        }
                                    }
                                    .padding(30)
                                }
                                ForEach(indexed) { entry in
                                    let row = entry.row
                                    let target = model.herdrTarget(for: row)
                                    Button { onCopy(row, false) } label: {
                                        RowView(row: row, index: entry.index, selected: entry.index == model.selection,
                                                showProject: model.scope == nil,
                                                differentDir: model.isDifferentDirectory(row),
                                                waiter: model.waiter(for: row.id),
                                                activePeriod: model.activePeriod,
                                                ageText: row.age(relativeTo: model.renderNow),
                                                herdrTarget: target)
                                            .equatable()
                                    }
                                        .buttonStyle(.plain)
                                        .id(row.id)
                                        .contextMenu {
                                            Button("Preview") { model.previewID = row.id }
                                            if !row.archived {
                                                Button("Copy with cd (⇧↩)") { onCopy(row, true) }
                                            }
                                            switch target {
                                            case .liveTerminal:
                                                Button("Jump to terminal (⌘J)") { onJump(row) }
                                            case .terminalClosedSpaceOpen(_, let spaceName), .spaceOpen(_, let spaceName):
                                                Button("Go to space \"\(spaceName)\" (⌘J)") { onJump(row) }
                                            case .terminalAndSpaceClosed:
                                                Button("Terminal & space closed") {}.disabled(true)
                                            case .none:
                                                if row.canJump {
                                                    Button("Jump to terminal (⌘J)") { onJump(row) }
                                                }
                                            }
                                            Divider()
                                            Button("Mark done (⌘D)") { onAction(row, "succeeded") }.disabled(!row.available || row.archived || model.blocker(for: row) != nil)
                                            Button("Mark failed (⌘⇧F)") { onAction(row, "failed") }.disabled(!row.available || row.archived || model.blocker(for: row) != nil)
                                            Button("Requeue (⌘R)") { onAction(row, "queued") }.disabled(!row.available)
                                            Button(row.archived ? "Restore (⌥↩)" : "Archive (⌥↩)") {
                                                onAction(row, row.archived ? "restore" : "archive")
                                            }
                                        }
                                }
                            }
                            .padding(6)
                        }
                        .onChange(of: model.selection) { _, s in
                            if indexed.indices.contains(s) { proxy.scrollTo(indexed[s].id) }
                        }
                    }
                }
            }
            .frame(minHeight: 240, maxHeight: .infinity)
            Divider()
            HStack(spacing: 10) {
                Text("↩ copy")
                Text("⇧↩ +cd")
                Button("Space / ⌘P preview") { model.togglePreview() }.buttonStyle(.plain)
                Text("⌘J jump · ⌘D done · ⌥↩ archive")
                if model.canUndoArchive { Button("Undo") { onUndo() }.buttonStyle(.plain) }
                Spacer()
                Text("esc / ⌘W")
            }
            .font(.system(size: 11))
            .foregroundStyle(.secondary)
            .padding(.horizontal, 14)
            .padding(.vertical, 8)
        }
        .frame(minWidth: 520, maxWidth: .infinity, minHeight: 360, maxHeight: .infinity)
        .background(.regularMaterial)
        .onAppear { focused = true }
        .onChange(of: model.focusNonce) { _, _ in focused = true }
    }
}

final class PickerController: NSObject, NSWindowDelegate {
    let model = PickerModel()
    let window = PickerWindow()
    let store: AppStore
    var keyMonitor: Any?
    var onCopied: ((Int, String) -> Void)?
    var onDismissedWhileActive: (() -> Void)?
    var onJumpRow: ((ClipRow) -> Void)?
    var onJumpSpace: ((String, String) -> Void)?
    private var hasPositioned = false

    init(store: AppStore) {
        self.store = store
        super.init()
        let host = ClickThroughHostingView(rootView: PickerView(model: model,
            onCopy: { [weak self] row, withCD in self?.copy(row, withCD: withCD) },
            onAction: { [weak self] row, action in self?.perform(row, action) },
            onUndo: { [weak self] in self?.store.undoArchive() },
            onToggleArchived: { [weak self] in self?.toggleArchived() },
            onToggleOlder: { [weak self] in self?.toggleOlder() },
            onJump: { [weak self] row in self?.jump(row) },
            onJumpSpace: { [weak self] id, name in self?.onJumpSpace?(id, name) }))
        window.contentView = host
        window.delegate = self
    }

    var isVisible: Bool { window.isVisible }
    var isKey: Bool { window.isKeyWindow }

    func windowShouldClose(_ sender: NSWindow) -> Bool {
        hide()
        return false
    }

    private func jump(_ row: ClipRow) {
        if let onJumpRow { onJumpRow(row) } else { jumpToOrigin(row) }
    }

    func toggleArchived() {
        model.showArchived.toggle()
        store.showArchived(model.showArchived)
        reload()
    }

    func toggleOlder() {
        guard store.activeWindowDays > 0 else { return }
        store.showOlder(!store.includedOlder)
        reload()
    }

    func reload() {
        let rows = model.showArchived ? store.allRows : store.rows
        let snap = store.snapshot
        model.batch {
            model.showOlder = store.includedOlder
            model.activeWindowDays = store.activeWindowDays
            model.hiddenOlderCount = store.hiddenOlderCount
            model.load(rows.reversed(), waiters: store.waiters, hidden: snap.hidden.reversed(),
                       groups: snap.groups,
                       pendingByProject: snap.pendingByProject,
                       pendingTotal: snap.pendingTotal)
            model.canUndoArchive = !store.undoIDs.isEmpty
        }
    }

    /// Resets the model for a fresh opening, before the window appears.
    func prepare(project: String?, activeDirectory: String?, previewID: Int? = nil, herdrState: HerdrDesktopState? = nil) {
        store.showArchived(false)
        store.showOlder(false)
        let rows = store.rows
        let snap = store.snapshot
        model.batch {
            model.home = project
            model.activeDirectory = activeDirectory
            model.query = ""
            model.showArchived = false
            model.showOlder = false
            model.activeWindowDays = store.activeWindowDays
            model.hiddenOlderCount = store.hiddenOlderCount
            if let herdrState { model.herdrState = herdrState }
            model.scope = previewID == nil ? project : nil
            model.load(rows.reversed(), waiters: store.waiters, hidden: snap.hidden.reversed(),
                       groups: snap.groups,
                       pendingByProject: snap.pendingByProject,
                       pendingTotal: snap.pendingTotal)
            model.canUndoArchive = !store.undoIDs.isEmpty
            // Always open on the newest clip, not the one selected last time.
            model.selection = 0
            model.previewID = previewID
            model.focusNonce &+= 1
        }
    }

    func show(project: String?, activeDirectory: String?, previewID: Int? = nil, herdrState: HerdrDesktopState? = nil) {
        prepare(project: project, activeDirectory: activeDirectory, previewID: previewID, herdrState: herdrState)
        let onAnyScreen = NSScreen.screens.contains { $0.visibleFrame.intersects(window.frame) }
        if !hasPositioned || !onAnyScreen {
            let size = NSSize(width: 660, height: 500)
            guard let frame = screenWithMouse()?.visibleFrame else { return }
            window.setFrame(NSRect(x: frame.midX - size.width / 2, y: frame.maxY - size.height - frame.height * 0.14,
                                   width: size.width, height: size.height), display: true)
            hasPositioned = true
        }
        NSApp.activate(ignoringOtherApps: true)
        window.makeKeyAndOrderFront(nil)
        if keyMonitor == nil {
            keyMonitor = NSEvent.addLocalMonitorForEvents(matching: .keyDown) { [weak self] e in self?.handle(e) ?? e }
        }
    }

    func hide() {
        if let m = keyMonitor { NSEvent.removeMonitor(m); keyMonitor = nil }
        if model.showArchived {
            model.showArchived = false
            store.showArchived(false)
        }
        model.showOlder = false
        store.showOlder(false)
        let wasActive = NSApp.isActive
        window.orderOut(nil)
        if wasActive { onDismissedWhileActive?() }
    }

    func copy(_ row: ClipRow, withCD: Bool = false) {
        if let cmd = store.copy(row.id, withCD: withCD, activeDir: model.activeDirectory, reviewed: row) {
            onCopied?(row.id, cmd)
        }
    }

    func perform(_ row: ClipRow, _ action: String) {
        let edit: ClipEdit
        switch action {
        case "archive": edit = .archive
        case "restore": edit = .restore
        default: edit = .status(action)
        }
        store.perform(edit, ids: [row.id], reviewed: row)
    }

    func handle(_ e: NSEvent) -> NSEvent? {
        guard window.isKeyWindow else { return e }
        let items = model.items
        let mods = e.modifierFlags.intersection([.command, .option, .control, .shift])
        let activeRow = model.previewRow ?? model.selectedRow
        switch Int(e.keyCode) {
        case kVK_Escape:
            if model.previewID != nil { model.previewID = nil } else { hide() }
        case kVK_ANSI_W where mods == .command:
            hide()
        case kVK_Space where model.query.isEmpty && mods.isEmpty:
            model.togglePreview()
        case kVK_ANSI_P where mods == .command:
            model.togglePreview()
        case kVK_ANSI_A where mods == [.command, .shift]:
            toggleArchived()
        case kVK_ANSI_O where mods == [.command, .shift]:
            toggleOlder()
        case kVK_ANSI_D where mods == .command:
            if let row = activeRow { perform(row, "succeeded") }
        case kVK_ANSI_F where mods == [.command, .shift]:
            if let row = activeRow { perform(row, "failed") }
        case kVK_ANSI_R where mods == .command:
            if let row = activeRow { perform(row, "queued") }
        case kVK_ANSI_J where mods == .command:
            if let row = activeRow { jump(row) }
        case kVK_ANSI_Z where mods == .command && model.canUndoArchive && (model.query.isEmpty || model.previewID != nil):
            store.undoArchive()
        case kVK_DownArrow where mods.isEmpty:
            if model.previewID != nil { return e }
            model.selection = min(model.selection + 1, max(items.count - 1, 0))
        case kVK_UpArrow where mods.isEmpty:
            if model.previewID != nil { return e }
            model.selection = max(model.selection - 1, 0)
        case kVK_Tab:
            if model.previewID != nil || !(mods.isEmpty || mods == .shift) { return e }
            model.step(mods.contains(.shift) ? -1 : 1)
        case kVK_LeftArrow, kVK_RightArrow:
            if model.previewID != nil || !mods.isEmpty { return e }
            // Arrows edit the search text once there is some; otherwise they switch project.
            guard model.query.isEmpty else { return e }
            model.step(Int(e.keyCode) == kVK_RightArrow ? 1 : -1)
        case kVK_Return, kVK_ANSI_KeypadEnter:
            guard mods.isEmpty || mods == .shift || mods == .option else { return e }
            guard let row = activeRow else { return nil }
            if mods.contains(.option) {
                perform(row, row.archived ? "restore" : "archive")
            } else {
                copy(row, withCD: mods.contains(.shift))
            }
        default:
            if mods == .command, let ch = e.charactersIgnoringModifiers, let n = Int(ch), (1...9).contains(n) {
                if n - 1 < items.count { copy(items[n - 1]) }
                return nil
            }
            return e
        }
        return nil
    }
}

// MARK: - Toast

final class ToastModel: ObservableObject {
    enum Style { case pending, copied, info }
    struct Content: Equatable {
        var style = Style.info
        var title = ""
        var cmd = ""
        var displayCmd = ""
        var lineCount = 0
        var note = ""
        var footer = ""
        var waiterLabel: String?
        var riskLevel = RiskLevel.none
        var riskReason: String?
        var sensitive = false
        var differentDir = false
        var machine: String?
        var queueIndex = 0
        var queueCount = 0
    }
    @Published var content = Content()
    /// Brief green wash when a copied toast is clicked again.
    @Published var flash = false
}

struct ToastActions {
    var onClose: (Bool) -> Void
    var onPreview: () -> Void
    var onCopyWithCD: () -> Void
    var onArchive: () -> Void
    var onMarkDone: () -> Void
    var onMarkFailed: () -> Void
    var onStep: (Int) -> Void
    var onDragChanged: () -> Void
    var onDragEnded: () -> Void
}

struct ToastView: View {
    @ObservedObject var model: ToastModel
    var actions: ToastActions

    private func queueNavigation(_ content: ToastModel.Content) -> some View {
        HStack(spacing: 2) {
            Button { actions.onStep(-1) } label: {
                Image(systemName: "chevron.left").font(.system(size: 9, weight: .bold))
                    .frame(width: 16, height: 16).contentShape(Rectangle())
            }.buttonStyle(.plain)
            Text("\(content.queueIndex + 1)/\(content.queueCount)")
                .font(.system(size: 10, design: .monospaced))
                .foregroundStyle(.secondary)
            Button { actions.onStep(1) } label: {
                Image(systemName: "chevron.right").font(.system(size: 9, weight: .bold))
                    .frame(width: 16, height: 16).contentShape(Rectangle())
            }.buttonStyle(.plain)
        }
        .foregroundStyle(.secondary)
    }

    private func header(_ content: ToastModel.Content, copied: Bool, danger: Bool) -> some View {
        let symbol = copied ? "checkmark.circle.fill" : danger ? "exclamationmark.triangle.fill" : "doc.on.clipboard.fill"
        let iconColor: Color = copied ? .green : danger ? .red : .accentColor
        let titleColor: Color = copied ? .green : danger ? .red : .primary
        return HStack(spacing: 6) {
            Image(systemName: symbol).foregroundStyle(iconColor)
            Text(content.title).font(.system(size: 12, weight: .semibold))
                .foregroundStyle(titleColor)
                .lineLimit(1)
            if let waiter = content.waiterLabel {
                Text("⏳ \(waiter)")
                    .font(.system(size: 9, weight: .semibold))
                    .padding(.horizontal, 5)
                    .padding(.vertical, 1)
                    .foregroundStyle(.white)
                    .background(Capsule().fill(Color.indigo))
                    .lineLimit(1)
            }
            Spacer(minLength: 4)
            if content.style == .pending && content.queueCount > 1 {
                queueNavigation(content)
            }
            if content.style != .info {
                Button {
                    let all = NSEvent.modifierFlags.contains(.option)
                    actions.onClose(all)
                } label: {
                    Image(systemName: "xmark").font(.system(size: 10, weight: .bold)).foregroundStyle(.secondary)
                        .frame(width: 16, height: 16)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .help("Dismiss clip (⌥-click to dismiss all)")
            }
        }
    }

    private func badge(_ label: String, color: Color) -> some View {
        Text(label)
            .font(.system(size: 9, weight: .semibold))
            .padding(.horizontal, 5).padding(.vertical, 1)
            .foregroundStyle(color)
            .background(Capsule().fill(color.opacity(0.16)))
    }

    @ViewBuilder
    private func badges(_ content: ToastModel.Content) -> some View {
        if content.riskLevel != .none || content.sensitive || content.differentDir || content.machine != nil {
            let reason = content.riskReason.map { ": \($0)" } ?? ""
            HStack(spacing: 5) {
                if let machine = content.machine { badge("on \(machine)", color: .blue) }
                if content.riskLevel == .danger {
                    badge("Destructive" + reason, color: .red)
                } else if content.riskLevel == .caution {
                    badge("Caution" + reason, color: .orange)
                }
                if content.sensitive { badge("Secret", color: .purple) }
                if content.differentDir { badge("Different dir", color: .orange) }
            }
        }
    }

    @ViewBuilder
    private func controls(_ content: ToastModel.Content, danger: Bool) -> some View {
        if content.style == .pending {
            HStack(spacing: 6) {
                if danger {
                    Button("Review & Copy") { actions.onPreview() }
                        .buttonStyle(.borderedProminent)
                        .tint(.red)
                } else {
                    Button("Preview") { actions.onPreview() }
                    if content.differentDir {
                        Button("Copy + cd") { actions.onCopyWithCD() }
                    }
                }
                Button("Archive") { actions.onArchive() }
                Spacer()
            }
            .controlSize(.mini)
        } else if content.style == .copied {
            HStack(spacing: 6) {
                Button("✓ Done") { actions.onMarkDone() }
                    .buttonStyle(.borderedProminent)
                    .tint(.green)
                Button("✗ Failed") { actions.onMarkFailed() }
                Spacer()
            }
            .controlSize(.mini)
        }
    }

    var body: some View {
        let content = model.content
        let copied = content.style == .copied
        let danger = content.style == .pending && content.riskLevel == .danger
        let wash = danger ? Color.red.opacity(0.08) : Color.green.opacity(model.flash ? 0.25 : copied ? 0.08 : 0)
        let border = danger ? Color.red.opacity(0.7) : copied ? Color.green.opacity(0.7) : Color.primary.opacity(0.08)
        let width: CGFloat = copied || danger ? 1.5 : 1
        VStack(alignment: .leading, spacing: 6) {
            header(content, copied: copied, danger: danger)
            badges(content)
            if !content.cmd.isEmpty {
                Text(content.displayCmd)
                    .font(.system(size: 12, design: .monospaced))
                    .lineLimit(4)
                    .frame(maxWidth: .infinity, alignment: .leading)
                if content.lineCount > 4 {
                    Text("+\(content.lineCount - 4) more lines")
                        .font(.system(size: 10))
                        .foregroundStyle(.secondary)
                }
            }
            if !content.note.isEmpty {
                Text(content.note).font(.system(size: 11)).foregroundStyle(.secondary).lineLimit(2)
            }
            controls(content, danger: danger)
            if !content.footer.isEmpty {
                Text(content.footer).font(.system(size: 10)).foregroundStyle(.tertiary)
            }
        }
        .padding(12)
        .frame(width: 400, alignment: .leading)
        .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 12))
        .background(RoundedRectangle(cornerRadius: 12).fill(wash))
        .overlay(RoundedRectangle(cornerRadius: 12).strokeBorder(border, lineWidth: width))
        .contentShape(Rectangle())
        .gesture(
            DragGesture(minimumDistance: 0)
                .onChanged { _ in actions.onDragChanged() }
                .onEnded { _ in actions.onDragEnded() }
        )
    }
}

/// One toast that changes state in place: pending (sticky, offers a new clip), copied (green, fades
/// with Done/Failed controls; hover holds it, click copies again), info (brief). Drag to move it and click ✕ to dismiss.
final class ToastController {
    let model = ToastModel()
    let panel = FloatingPanel(focusable: false)
    var onClick: (() -> Void)?
    /// Called when the user closes the toast with ✕ (`true` = ⌥-click dismiss all).
    var onDismiss: ((Bool) -> Void)?
    /// Only the active fade can advance the queue. Hover and drag pause it.
    var onTimedOut: (() -> Void)?
    var onPreview: ((Int) -> Void)?
    var onCopyWithCD: ((ClipRow) -> Void)?
    var onArchive: ((ClipRow) -> Void)?
    var onOutcome: ((ClipRow, String) -> Void)?
    var onStep: ((Int) -> Void)?
    /// Clip a pending toast is offering, so it can close once that clip is copied elsewhere.
    var clipID: Int?
    /// Clip currently shown (pending or copied) for action buttons.
    private(set) var activeRow: ClipRow?
    private var host: ClickThroughHostingView<AnyView>?
    private var timer: DispatchWorkItem?
    /// Bumped on every state change so stale fade completions are ignored.
    private var generation = 0
    private var hovering = false
    /// Prevents the cursor still sitting over the toast right after clicking to copy from trapping the fade.
    private var ignoreHoverUntilExit = false
    private var dragStartMouse: NSPoint?
    private var dragStartOrigin: NSPoint?
    private var isDragging = false
    private var customTopLeft: NSPoint?
    private var hold: Double?
    private var fade = 0.0

    func show(_ style: ToastModel.Style, title: String, cmd: String, displayCmd: String? = nil, note: String = "", footer: String = "",
              row: ClipRow? = nil, waiterLabel: String? = nil,
              riskLevel: RiskLevel = .none, riskReason: String? = nil, sensitive: Bool = false,
              differentDir: Bool = false, queueIndex: Int = 0, queueCount: Int = 0,
              extendedHold: Bool = false, onClick: (() -> Void)? = nil) {
        self.onClick = onClick
        self.clipID = style == .pending ? row?.id : nil
        self.activeRow = row
        let wasCopied = panel.isVisible && model.content.style == .copied && style == .copied
        let content = ToastModel.Content(style: style, title: title, cmd: cmd, displayCmd: displayCmd ?? displayCommand(cmd),
                                        lineCount: cmd.isEmpty ? 0 : cmd.components(separatedBy: "\n").count,
                                        note: note, footer: footer, waiterLabel: waiterLabel, riskLevel: riskLevel,
                                        riskReason: riskReason, sensitive: sensitive, differentDir: differentDir,
                                        machine: row?.machine, queueIndex: queueIndex, queueCount: queueCount)
        let changed = model.content != content
        if changed { model.content = content }
        switch style {
        case .pending: (hold, fade) = (nil, 0)
        case .copied: (hold, fade) = extendedHold ? (2.0, 1.0) : (1.2, 0.8)
        case .info: (hold, fade) = (1.5, 0.6)
        }
        ignoreHoverUntilExit = (style == .copied) && hovering
        if wasCopied { pulse() }
        if changed || !panel.isVisible { present() } else { panel.alphaValue = 1 }
        schedule()
    }

    private func present() {
        // The last display can disappear during sleep or a dock change.
        guard let fallback = screenWithMouse() else { return }
        if host == nil {
            let actions = ToastActions(
                onClose: { [weak self] all in self?.dismiss(all: all) },
                onPreview: { [weak self] in if let id = self?.activeRow?.id { self?.onPreview?(id) } },
                onCopyWithCD: { [weak self] in if let row = self?.activeRow { self?.onCopyWithCD?(row) } },
                onArchive: { [weak self] in if let row = self?.activeRow { self?.onArchive?(row) } },
                onMarkDone: { [weak self] in if let row = self?.activeRow { self?.onOutcome?(row, "succeeded") } },
                onMarkFailed: { [weak self] in if let row = self?.activeRow { self?.onOutcome?(row, "failed") } },
                onStep: { [weak self] delta in self?.onStep?(delta) },
                onDragChanged: { [weak self] in self?.handleDragChanged() },
                onDragEnded: { [weak self] in self?.handleDragEnded() }
            )
            let view = ToastView(model: model, actions: actions)
            let h = ClickThroughHostingView(rootView: AnyView(view))
            h.onHover = { [weak self] inside in self?.hover(inside) }
            host = h
            panel.contentView = h
        }
        host?.layoutSubtreeIfNeeded()
        let size = host?.fittingSize ?? .zero
        let origin: NSPoint
        if let anchor = customTopLeft {
            let screen = panel.screen ?? NSScreen.screens.first { $0.frame.contains(anchor) } ?? fallback
            let visible = screen.visibleFrame
            let x = min(max(anchor.x, visible.minX), max(visible.minX, visible.maxX - size.width))
            let y = min(max(anchor.y - size.height, visible.minY), max(visible.minY, visible.maxY - size.height))
            origin = NSPoint(x: x, y: y)
        } else {
            // Keep the top-right corner pinned while updating in place; fresh pending toasts follow the active screen.
            let screen = (panel.isVisible && model.content.style == .copied) ? (panel.screen ?? fallback) : fallback
            let frame = screen.visibleFrame
            origin = NSPoint(x: frame.maxX - size.width - 14, y: frame.maxY - size.height - 10)
        }
        panel.setFrame(NSRect(origin: origin, size: size), display: true)
        panel.alphaValue = 1
        panel.orderFrontRegardless()
    }

    private func handleDragChanged() {
        let mouse = NSApp.currentEvent.flatMap { event in
            event.window?.convertPoint(toScreen: event.locationInWindow)
        } ?? NSEvent.mouseLocation
        guard let startMouse = dragStartMouse, let startOrigin = dragStartOrigin else {
            dragStartMouse = mouse
            dragStartOrigin = panel.frame.origin
            isDragging = false
            return
        }
        let dx = mouse.x - startMouse.x
        let dy = mouse.y - startMouse.y
        if !isDragging, hypot(dx, dy) >= 4 {
            isDragging = true
            generation += 1
            timer?.cancel()
            panel.alphaValue = 1
        }
        if isDragging {
            panel.setFrameOrigin(NSPoint(x: startOrigin.x + dx, y: startOrigin.y + dy))
        }
    }

    private func handleDragEnded() {
        let dragged = isDragging
        dragStartMouse = nil
        dragStartOrigin = nil
        isDragging = false
        if dragged {
            customTopLeft = NSPoint(x: panel.frame.minX, y: panel.frame.maxY)
            schedule()
        } else {
            onClick?()
        }
    }

    private func pulse() {
        guard !model.flash else { return }
        model.flash = true
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.18) { [weak self] in self?.model.flash = false }
    }

    /// Hold fully visible, then fade out; hovering cancels and restarts it on exit.
    private func schedule() {
        generation += 1
        timer?.cancel()
        guard let hold, !isDragging, !(hovering && !ignoreHoverUntilExit) else { return }
        let gen = generation
        let work = DispatchWorkItem { [weak self] in
            guard let self, gen == self.generation else { return }
            NSAnimationContext.runAnimationGroup({ ctx in
                ctx.duration = self.fade
                ctx.timingFunction = CAMediaTimingFunction(name: .easeIn)
                self.panel.animator().alphaValue = 0
            }, completionHandler: { [weak self] in
                guard let self, gen == self.generation else { return }
                self.hide()
                self.onTimedOut?()
            })
        }
        timer = work
        DispatchQueue.main.asyncAfter(deadline: .now() + hold, execute: work)
    }

    func hover(_ inside: Bool) {
        hovering = inside
        if !inside { ignoreHoverUntilExit = false }
        guard panel.isVisible, hold != nil, !isDragging else { return }
        if inside {
            guard !ignoreHoverUntilExit else { return }
            generation += 1
            timer?.cancel()
            NSAnimationContext.runAnimationGroup { ctx in
                ctx.duration = 0.15
                panel.animator().alphaValue = 1
            }
        } else {
            schedule()
        }
    }

    func updateFooter(for rowID: Int, text: String) {
        guard panel.isVisible, model.content.style == .copied, activeRow?.id == rowID else { return }
        if model.content.footer != text {
            model.content.footer = text
        }
    }

    func hide() {
        generation += 1
        timer?.cancel()
        clipID = nil
        activeRow = nil
        onClick = nil
        hovering = false
        ignoreHoverUntilExit = false
        dragStartMouse = nil
        dragStartOrigin = nil
        isDragging = false
        customTopLeft = nil
        panel.orderOut(nil)
    }

    func dismiss(all: Bool) {
        if let onDismiss { onDismiss(all) } else { hide() }
    }
}

/// AppKit delays a standard menu item's target action while flashing the selection.
/// Receive the mouse release in the row so the pasteboard is available immediately.
/// The menu item keeps its ordinary target and action for keyboard and accessibility use.
final class CopyMenuRow: NSView {
    private weak var item: NSMenuItem?
    private let copyItem: (NSMenuItem) -> Void
    private let titleFont = NSFont.menuFont(ofSize: 0)
    private let detailFont = NSFont.systemFont(ofSize: NSFont.smallSystemFontSize)
    private let detail: String
    private var hovering = false

    init(item: NSMenuItem, copy: @escaping (NSMenuItem) -> Void) {
        self.copyItem = copy
        self.item = item
        if #available(macOS 14.4, *) { detail = item.subtitle ?? "" } else { detail = "" }
        let titleWidth = (item.title as NSString).size(withAttributes: [.font: titleFont]).width
        let detailWidth = (detail as NSString).size(withAttributes: [.font: detailFont]).width
        let width = min(600, ceil(max(titleWidth, detailWidth)) + 40)
        super.init(frame: NSRect(x: 0, y: 0, width: width, height: detail.isEmpty ? 23 : 38))
        autoresizingMask = [.width]
        toolTip = item.toolTip
        setAccessibilityElement(true)
        setAccessibilityRole(.menuItem)
        setAccessibilityLabel(item.title)
        setAccessibilityHelp(item.toolTip)
        setAccessibilityEnabled(item.isEnabled)
    }

    required init?(coder: NSCoder) { nil }

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        trackingAreas.forEach(removeTrackingArea)
        addTrackingArea(NSTrackingArea(rect: .zero, options: [.inVisibleRect, .activeAlways, .mouseEnteredAndExited],
                                       owner: self, userInfo: nil))
    }

    override func mouseEntered(with event: NSEvent) { hovering = true; needsDisplay = true }
    override func mouseExited(with event: NSEvent) { hovering = false; needsDisplay = true }
    override func viewDidMoveToWindow() { super.viewDidMoveToWindow(); hovering = false }

    override func draw(_ dirtyRect: NSRect) {
        guard let item else { return }
        let selected = item.isEnabled && (hovering || item.isHighlighted)
        if selected {
            NSColor.selectedContentBackgroundColor.setFill()
            NSBezierPath(roundedRect: bounds.insetBy(dx: 4, dy: 1), xRadius: 4, yRadius: 4).fill()
        }
        let color: NSColor = selected ? .selectedMenuItemTextColor : item.isEnabled ? .labelColor : .disabledControlTextColor
        let paragraph = NSMutableParagraphStyle()
        paragraph.lineBreakMode = .byTruncatingTail
        let title: [NSAttributedString.Key: Any] = [.font: titleFont, .foregroundColor: color, .paragraphStyle: paragraph]
        let y = bounds.height - 20
        (item.title as NSString).draw(in: NSRect(x: 23, y: y, width: bounds.width - 33, height: 18), withAttributes: title)
        if item.state == .on { ("✓" as NSString).draw(at: NSPoint(x: 6, y: y), withAttributes: title) }
        if !detail.isEmpty {
            let secondary: NSColor = selected ? color : item.isEnabled ? .secondaryLabelColor : .disabledControlTextColor
            (detail as NSString).draw(in: NSRect(x: 23, y: 2, width: bounds.width - 33, height: 16),
                                      withAttributes: [.font: detailFont, .foregroundColor: secondary, .paragraphStyle: paragraph])
        }
    }

    override func mouseDown(with event: NSEvent) {}
    override func mouseUp(with event: NSEvent) {
        if bounds.contains(convert(event.locationInWindow, from: nil)) { _ = press() }
    }
    override func accessibilityPerformPress() -> Bool { press() }

    private func press() -> Bool {
        guard let item, item.isEnabled else { return false }
        let menu = item.menu
        copyItem(item)
        menu?.cancelTrackingWithoutAnimation()
        return true
    }
}

// MARK: - Clips from other machines

/// Keeps `agent-clip remote watch` running while machines are configured. The CLI does the work,
/// exits when the machine list changes, and stops when this process closes its stdin.
final class RemoteWatch {
    private let configURL = storeDir.appendingPathComponent("machines.json")
    private var process: Process?
    private var input: Pipe?
    private var starting = false
    private var notBefore = Date.distantPast

    /// Called at launch and whenever the store directory changes.
    func ensureRunning() {
        dispatchPrecondition(condition: .onQueue(.main))
        guard process == nil, !starting, FileManager.default.fileExists(atPath: configURL.path) else { return }
        starting = true
        // A watcher that keeps failing (an older CLI, say) is retried at a slow, steady rate.
        DispatchQueue.main.asyncAfter(deadline: .now() + max(0, notBefore.timeIntervalSinceNow)) { [weak self] in
            self?.start()
        }
    }

    private func start() {
        DispatchQueue.global(qos: .utility).async {
            let p = cliProcess(["remote", "watch", "--attached"])
            DispatchQueue.main.async {
                self.starting = false
                guard let p, FileManager.default.fileExists(atPath: self.configURL.path) else { return }
                let input = Pipe()
                p.standardInput = input
                let started = Date()
                p.terminationHandler = { _ in
                    DispatchQueue.main.async {
                        self.process = nil
                        self.input = nil
                        self.notBefore = Date().addingTimeInterval(Date().timeIntervalSince(started) < 5 ? 30 : 0)
                        self.ensureRunning()
                    }
                }
                guard (try? p.run()) != nil else { return }
                self.process = p
                self.input = input
            }
        }
    }
}

// MARK: - App

final class AppDelegate: NSObject, NSApplicationDelegate, NSMenuDelegate {
    let statusItem = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
    let menu = NSMenu()
    let store: AppStore
    let herdrMonitor = HerdrDesktopMonitor()
    private let customJump: ((ClipRow) -> Void)?
    init(store: AppStore = AppStore(), jump: ((ClipRow) -> Void)? = nil) {
        self.store = store
        self.customJump = jump
        super.init()
        connectToastActions()
    }
    /// Built on first use so the SwiftUI picker costs nothing until it is opened.
    lazy var picker: PickerController = {
        let p = PickerController(store: store)
        p.onCopied = { [weak self] id, cmd in self?.confirmCopy(id, cmd) }
        p.onDismissedWhileActive = { [weak self] in self?.yieldFocusToPreviousApp() }
        p.onJumpRow = { [weak self] row in self?.performJump(row, explicit: true) }
        p.onJumpSpace = { [weak self] spaceID, spaceName in
            focusHerdrSpace(spaceID: spaceID, spaceName: spaceName) { feedback in
                self?.handleJumpFeedback(feedback, rowID: nil, explicit: true)
            }
        }
        return p
    }()
    var pickerLoaded = false
    let toast = ToastController()
    /// Clips waiting for a toast, oldest first (with waited-on clips prioritized); `toastIndex` selects which one is shown.
    var toastQueue: [Int] = []
    var toastIndex = 0
    var activeWaiters: [Int: WaiterInfo] = [:]
    var watcher: StoreWatcher?
    private var arrivals = ToastArrivals()
    private var linkedKey: String?
    let remoteWatch = RemoteWatch()
    /// Most recently active non-Agent-Clip application, so dismissing or clicking a toast returns focus cleanly.
    var lastExternalApp: NSRunningApplication?
    /// Project and directory of the front terminal tab, resolved when the menu opens or a terminal activates.
    private var projectRequest = 0
    var activeProject: String?
    var activeDirectory: String?
    var hotkeyWarnings: [String] = []
    var filterSetting: String {
        get { UserDefaults.standard.string(forKey: "projectFilter") ?? autoProject }
        set { UserDefaults.standard.set(newValue, forKey: "projectFilter") }
    }
    /// The project actually filtered on; Auto falls back to All when no terminal project is known.
    var filter: String {
        filterSetting == autoProject ? (activeProject ?? allProjects) : filterSetting
    }
    var activeWindowDays: Int {
        get { UserDefaults.standard.object(forKey: "activeWindowDays") as? Int ?? defaultActiveWindowDays }
        set {
            let clamped = max(0, newValue)
            UserDefaults.standard.set(clamped, forKey: "activeWindowDays")
            store.setActiveWindowDays(clamped)
            if clamped == 0 { store.showOlder(false) }
            if pickerLoaded, picker.isVisible { picker.reload() }
        }
    }
    var toastsEnabled: Bool {
        get { UserDefaults.standard.object(forKey: "toasts") as? Bool ?? true }
        set { UserDefaults.standard.set(newValue, forKey: "toasts") }
    }
    var jumpEnabled: Bool {
        get { UserDefaults.standard.object(forKey: "jumpToSession") as? Bool ?? true }
        set { UserDefaults.standard.set(newValue, forKey: "jumpToSession") }
    }

    private func handleJumpFeedback(_ feedback: JumpFeedback, rowID: Int?, explicit: Bool) {
        switch feedback {
        case .focusedTerminal, .focusedExternal:
            break
        case let .focusedSpace(spaceName, terminalClosed):
            if terminalClosed {
                if let rowID, !explicit {
                    toast.updateFooter(for: rowID, text: "Terminal closed · switched to space \(spaceName)")
                } else {
                    toast.show(.info, title: "Terminal closed", cmd: "Switched to Herdr space: \(spaceName)")
                }
            } else if explicit {
                toast.show(.info, title: "Switched to Herdr space", cmd: spaceName)
            }
        case let .terminalAndSpaceClosed(spaceName):
            if let rowID, !explicit {
                toast.updateFooter(for: rowID, text: "Origin terminal & space closed")
            } else {
                let msg = spaceName.map { "Herdr space \"\($0)\" is not open" } ?? "Origin terminal and Herdr space are closed"
                toast.show(.info, title: "Terminal & space closed", cmd: msg)
            }
        case let .unavailable(message):
            if explicit {
                toast.show(.info, title: "Cannot jump to terminal", cmd: message)
            } else if let rowID {
                toast.updateFooter(for: rowID, text: message)
            }
        }
    }

    func performJump(_ row: ClipRow, explicit: Bool) {
        if let customJump {
            customJump(row)
            return
        }
        jumpToOrigin(
            row,
            guessSpace: explicit,
            onState: { [weak self] state in
                self?.herdrMonitor.publish(state)
            },
            onFeedback: { [weak self] feedback in
                self?.handleJumpFeedback(feedback, rowID: row.id, explicit: explicit)
            }
        )
    }

    func yieldFocusToPreviousApp() {
        guard NSApp.isActive, let target = lastExternalApp, !target.isTerminated else { return }
        if #available(macOS 14.0, *) {
            NSApp.yieldActivation(to: target)
        }
        target.activate()
    }

    /// Toast click: copy (or open preview if destructive), then bring forward the session that queued the clip.
    func toastCopy(_ row: ClipRow, withCD: Bool = false) {
        let id = row.id
        if row.risk == .danger, toast.model.content.style == .pending {
            openPreview(id: id)
            return
        }
        guard let cmd = store.copy(id, withCD: withCD, activeDir: activeDirectory, reviewed: row) else { return }
        confirmCopy(id, cmd, fromToast: true)
    }

    /// An `agent-clip://copy/KEY` link from an agent's reply. Read the store before copying: the clip
    /// may be a moment old, and the link may have just launched the app.
    func application(_ application: NSApplication, open urls: [URL]) {
        linkedKey = urls.compactMap(clipKey(from:)).last ?? ""
        if watcher != nil { store.refresh() }
    }

    func copyLinked(_ key: String) {
        guard let row = store.row(forKey: key) else {
            toast.show(.info, title: "Nothing to copy", cmd: "This clip was archived, or it isn't on this Mac.")
            yieldFocusToPreviousApp()
            return
        }
        if row.risk == .danger { openPreview(id: row.id); return }
        let cmd = store.copy(row.id, reviewed: row)
        // Opening a link activates this app, unlike clicking a toast.
        yieldFocusToPreviousApp()
        if let cmd { confirmCopy(row.id, cmd, fromToast: true) }
    }

    func openPreview(id: Int) {
        pickerLoaded = true
        herdrMonitor.refreshAsync(includeStatus: false)
        picker.show(project: filter == allProjects ? nil : filter,
                    activeDirectory: activeDirectory,
                    previewID: id,
                    herdrState: herdrMonitor.current)
    }

    /// Capture the target on main; send events and resolve the directory on a worker.
    func resolveActiveProjectAsync(_ completion: @escaping (Bool) -> Void) {
        guard filterSetting == autoProject, let source = frontTerminalSource() else { completion(false); return }
        projectRequest &+= 1
        let request = projectRequest
        DispatchQueue.global(qos: .userInitiated).async {
            let herdrState = source == .herdr ? HerdrDesktopState.load(includeStatus: true) : nil
            let rawDir: String?
            if let herdrState {
                rawDir = herdrFocusedDirectory(herdrState)
            } else {
                rawDir = directory(from: source)
            }
            let dir = rawDir.flatMap { $0.isEmpty ? nil : realPath($0) }
            let project = dir.map(projectName(forDirectory:))
            DispatchQueue.main.async {
                if let herdrState, herdrState.available {
                    self.herdrMonitor.publish(herdrState)
                }
                guard request == self.projectRequest, self.filterSetting == autoProject,
                      let dir, let project else { completion(false); return }
                let changed = dir != self.activeDirectory || project != self.activeProject
                self.activeDirectory = dir
                self.activeProject = project
                completion(changed)
            }
        }
    }

    func clearToastQueue() {
        toastQueue.removeAll()
        toastIndex = 0
        toast.hide()
    }

    private func connectToastActions() {
        store.onRefreshed = { [weak self] in
            guard let self, let key = self.linkedKey else { return }
            self.linkedKey = nil
            self.copyLinked(key)
        }
        toast.onTimedOut = { [weak self] in self?.showNextToast() }
        toast.onDismiss = { [weak self] dismissAll in
            guard let self else { return }
            if dismissAll {
                self.clearToastQueue()
                return
            }
            if let current = self.toast.clipID {
                self.toastQueue.removeAll { $0 == current }
            }
            // A confirmation has no pending clip ID. Closing it should
            // reveal the next queued command, even if the queue just grew.
            self.toast.hide()
            self.showNextToast()
        }
        toast.onPreview = { [weak self] id in self?.openPreview(id: id) }
        toast.onCopyWithCD = { [weak self] row in self?.toastCopy(row, withCD: true) }
        toast.onArchive = { [weak self] row in
            guard let self, self.store.perform(.archive, ids: [row.id], reviewed: row) else { return }
            self.toastQueue.removeAll { $0 == row.id }
            self.showNextToast()
        }
        toast.onOutcome = { [weak self] row, state in
            guard let self else { return }
            let id = row.id
            guard self.store.perform(.status(state), ids: [id], reviewed: row) else { return }
            if self.toastQueue.isEmpty {
                let display = self.store.row(for: id)?.displayLabel() ?? "#\(id)"
                let label = state == "succeeded" ? "Marked \(display) done" : "Marked \(display) failed"
                self.toast.show(.info, title: label, cmd: "")
            } else {
                if self.toast.model.content.style == .copied { self.toast.hide() }
                self.showNextToast()
            }
        }
        toast.onStep = { [weak self] delta in
            guard let self, !self.toastQueue.isEmpty else { return }
            let n = self.toastQueue.count
            self.toastIndex = (self.toastIndex + delta + n) % n
            self.showNextToast()
        }
    }

    func applicationDidFinishLaunching(_ note: Notification) {
        onStoreError = { [weak self] message in
            DispatchQueue.main.async { self?.toast.show(.info, title: "Clip action failed", cmd: message) }
        }
        menu.delegate = self
        menu.autoenablesItems = false
        statusItem.button?.target = self
        statusItem.button?.action = #selector(statusClicked)
        statusItem.button?.sendAction(on: [.leftMouseUp, .rightMouseUp])
        statusItem.button?.imagePosition = .imageOnly
        statusItem.button?.image = NSImage(systemSymbolName: "doc.on.clipboard", accessibilityDescription: "Agent Clip")
        statusItem.button?.title = ""
        if let front = NSWorkspace.shared.frontmostApplication,
           front.bundleIdentifier != Bundle.main.bundleIdentifier {
            lastExternalApp = front
        }
        store.setActiveWindowDays(activeWindowDays)
        herdrMonitor.onUpdate = { [weak self] state in
            guard let self, self.pickerLoaded else { return }
            self.picker.model.herdrState = state
        }
        var initial = true
        store.onChange = { [weak self] confirmingCopy in
            guard let self else { return }
            if initial {
                _ = self.arrivals.update(self.store.snapshot)
                initial = false
            }
            self.storeChanged(confirmingCopy: confirmingCopy)
        }
        watcher = StoreWatcher { [weak self] in
            self?.store.refresh()
            self?.remoteWatch.ensureRunning()
        }
        remoteWatch.ensureRunning()
        // launchd starts the executable directly, which doesn't tell macOS about the link scheme.
        DispatchQueue.global(qos: .utility).async { LSRegisterURL(Bundle.main.bundleURL as CFURL, true) }
        resolveActiveProjectAsync { _ in }
        herdrMonitor.refreshAsync(includeStatus: false)
        NSWorkspace.shared.notificationCenter.addObserver(
            forName: NSWorkspace.didActivateApplicationNotification, object: nil, queue: .main
        ) { [weak self] note in
            guard let self else { return }
            if let app = note.userInfo?[NSWorkspace.applicationUserInfoKey] as? NSRunningApplication,
               app.bundleIdentifier != Bundle.main.bundleIdentifier {
                self.lastExternalApp = app
            }
            self.resolveActiveProjectAsync { changed in
                guard changed, self.pickerLoaded, self.picker.isVisible else { return }
                let project = self.filter == allProjects ? nil : self.filter
                self.picker.model.batch {
                    self.picker.model.home = project
                    self.picker.model.activeDirectory = self.activeDirectory
                }
            }
        }
        if registerHotKey(id: 1, keyCode: kVK_ANSI_C, modifiers: cmdKey | shiftKey, handler: { [weak self] in self?.togglePicker() }) != noErr {
            hotkeyWarnings.append("⌘⇧C (picker) is already in use by another app")
        }
        if registerHotKey(id: 2, keyCode: kVK_ANSI_C, modifiers: controlKey | optionKey, handler: { [weak self] in
            self?.resolveActiveProjectAsync { _ in self?.copyNewest() }
        }) != noErr {
            hotkeyWarnings.append("⌃⌥C (copy newest) is already in use by another app")
        }
        if !hotkeyWarnings.isEmpty {
            toast.show(.info, title: "Hotkey conflict", cmd: hotkeyWarnings.joined(separator: "\n"))
        }
    }

    var visibleRows: [ClipRow] {
        filter == allProjects ? store.rows : store.rows.filter { $0.project == filter }
    }

    /// Track readiness across refreshes so retries, waiters, and newly unblocked group steps get a toast.
    func storeChanged(confirmingCopy: Bool = false) {
        let rows = store.rows
        let prevWaiters = Set(activeWaiters.keys)
        activeWaiters = store.waiters
        let newWaiters = Set(activeWaiters.keys)
        // Compute readiness once per store change rather than rebuilding GroupIndex multiple times.
        let pending = store.snapshot.ready
        if pickerLoaded, picker.isVisible {
            picker.reload()
        }
        // Archived clips drop out of `rows`, so a missing clip counts as handled too.
        let newlyReady = arrivals.update(store.snapshot)
        // The cached Herdr state predates these clips; look up their terminals.
        if pickerLoaded, picker.isVisible,
           newlyReady.contains(where: { store.row(for: $0)?.canFocusHerdr == true }) {
            herdrMonitor.refreshAsync()
        }
        let before = toastQueue
        toastQueue.removeAll { !pending.contains($0) }
        if toastsEnabled {
            for id in newlyReady.sorted() where !toastQueue.contains(id) {
                toastQueue.append(id)
            }
            // Promote any newly waited-on pending clips to the front of the toast queue.
            for id in newWaiters.subtracting(prevWaiters).sorted() where pending.contains(id) {
                toastQueue.removeAll { $0 == id }
                toastQueue.insert(id, at: 0)
                toastIndex = 0
            }
        }
        if !toastQueue.isEmpty {
            toastIndex = min(toastIndex, toastQueue.count - 1)
        } else {
            toastIndex = 0
        }
        // Expiry or replacement also invalidates actions on a copied toast.
        if !confirmingCopy, let offered = toast.activeRow, toast.model.content.style == .copied,
           store.row(for: offered.id).map({ $0.available && offered.matchesReview($0.record) }) != true {
            toast.hide()
            showNextToast()
        }
        // Replacing an already queued clip or changing its waiter badge must refresh the toast.
        let offerChanged = rows.first { $0.id == toast.clipID }.map {
            toast.activeRow?.revision != $0.revision || toast.model.content.cmd != $0.cmd || toast.model.content.note != $0.toastNote
                || toast.model.content.waiterLabel != activeWaiters[$0.id]?.label
        } ?? false
        // Copy confirmation replaces the current toast in place as soon as this callback returns.
        if !confirmingCopy && (toastQueue != before || offerChanged || prevWaiters != newWaiters) { showNextToast() }
    }

    /// Offers the current clip in the burst queue (waited-on clips prioritized, else oldest first).
    func showNextToast() {
        // A copied toast is on screen and will hand over to the next clip itself.
        guard !(toast.panel.isVisible && toast.model.content.style == .copied) else { return }
        guard !toastQueue.isEmpty else {
            toastIndex = 0
            if toast.clipID != nil { toast.hide() }
            return
        }
        toastIndex = max(0, min(toastIndex, toastQueue.count - 1))
        let id = toastQueue[toastIndex]
        guard let row = store.row(for: id) else {
            toastQueue.remove(at: toastIndex)
            showNextToast()
            return
        }
        let differentDir = activeDirectory.flatMap { active in
            row.machine == nil && !row.canonicalCWD.isEmpty && row.canonicalCWD != active
        } ?? false
        let waiterLabel = activeWaiters[row.id]?.label
        let footer = row.risk == .danger
            ? "Destructive command — click to review in Preview"
            : "Click to copy  ·  drag to move  ·  ⌘⇧C picker"
        toast.show(.pending, title: "\(row.project) · \(row.displayLabel())", cmd: row.cmd, displayCmd: row.displayCmd, note: row.toastNote,
                   footer: footer, row: row, waiterLabel: waiterLabel,
                   riskLevel: row.risk, riskReason: row.riskReason, sensitive: row.sensitive,
                   differentDir: differentDir, queueIndex: toastIndex, queueCount: toastQueue.count) { [weak self] in
            self?.toastCopy(row)
        }
    }

    func confirmCopy(_ id: Int, _ cmd: String, fromToast: Bool = false) {
        let row = store.row(for: id)
        let display = row?.displayLabel() ?? "#\(id)"
        let project = row.map { " · \($0.project)" } ?? ""
        toastQueue.removeAll { $0 == id }
        toastIndex = min(toastIndex, max(toastQueue.count - 1, 0))
        let waiterLabel = activeWaiters[id]?.label
        let extended = waiterLabel != nil || row?.group != nil
        let next = toastQueue.isEmpty ? "Click to copy again  ·  mark Done or Failed above" : "Click to copy again  ·  next clip in a moment"
        toast.show(.copied, title: "Copied \(display)\(project)", cmd: cmd, displayCmd: row.flatMap { $0.cmd.utf8.elementsEqual(cmd.utf8) ? $0.displayCmd : nil }, note: row?.toastNote ?? "",
                   footer: next, row: row, waiterLabel: waiterLabel, extendedHold: extended) { [weak self] in
            if let row { self?.toastCopy(row) }
        }
        // All copies of clips queued from Herdr return there. Ordinary terminal tabs keep
        // the toast-only behavior so copying from the picker can stay in place.
        if jumpEnabled, let row, row.canFocusHerdr || (fromToast && row.canJump) {
            performJump(row, explicit: false)
        } else if fromToast && (!pickerLoaded || !picker.isKey) {
            yieldFocusToPreviousApp()
        }
    }

    /// Left click toggles the picker window; right or ⌃-click shows the settings menu.
    @objc func statusClicked() {
        let event = NSApp.currentEvent
        if event?.type == .rightMouseUp || event?.modifierFlags.contains(.control) == true {
            statusItem.menu = menu
            statusItem.button?.performClick(nil)
            statusItem.menu = nil
        } else {
            togglePicker()
        }
    }

    func togglePicker() {
        if pickerLoaded, picker.isVisible { picker.hide(); return }
        pickerLoaded = true
        let front = frontTerminalSource()
        resolveActiveProjectAsync { changed in
            guard changed, self.picker.isVisible else { return }
            let project = self.filter == allProjects ? nil : self.filter
            self.picker.model.batch {
                self.picker.model.home = project
                self.picker.model.activeDirectory = self.activeDirectory
                self.picker.model.scope = project
            }
        }
        if filterSetting != autoProject || front != .herdr {
            herdrMonitor.refreshAsync(includeStatus: false)
        }
        picker.show(project: filter == allProjects ? nil : filter,
                    activeDirectory: activeDirectory,
                    herdrState: herdrMonitor.current)
    }

    /// Newest uncopied clip in the current filter, else the newest one.
    func copyNewest() {
        let groups = store.groups
        let shown = visibleRows.filter { $0.available && groups.blocker(for: $0) == nil }
        guard let row = shown.last(where: { !$0.copied }) ?? shown.last else {
            toast.show(.info, title: "Nothing queued", cmd: filter == allProjects ? "" : filter)
            return
        }
        if let cmd = store.copy(row.id) { confirmCopy(row.id, cmd) }
    }

    func menuWillOpen(_ menu: NSMenu) {
        resolveActiveProjectAsync { changed in
            if changed { self.menuNeedsUpdate(menu) }
        }
    }

    // Opening the menu reads the latest published snapshot.
    func menuNeedsUpdate(_ menu: NSMenu) {
        menu.removeAllItems()
        let shown = visibleRows
        let projectCounts = store.snapshot.projectCounts
        let label = filter == allProjects ? "All" : filter
        let filterItem = NSMenuItem(title: "Project: \(label)\(filterSetting == autoProject ? "  (auto)" : "")", action: nil, keyEquivalent: "")
        let sub = NSMenu()
        let autoItem = NSMenuItem(title: "Auto (front terminal)", action: #selector(setFilter(_:)), keyEquivalent: "")
        autoItem.target = self
        autoItem.representedObject = autoProject
        autoItem.state = filterSetting == autoProject ? .on : .off
        sub.addItem(autoItem)
        let allItem = NSMenuItem(title: "All", action: #selector(setFilter(_:)), keyEquivalent: "")
        allItem.target = self
        allItem.representedObject = allProjects
        allItem.state = filterSetting == allProjects ? .on : .off
        sub.addItem(allItem)
        sub.addItem(.separator())
        for name in projectCounts.keys.sorted(by: { $0.localizedCaseInsensitiveCompare($1) == .orderedAscending }) {
            let item = NSMenuItem(title: "\(name)  (\(projectCounts[name]!))", action: #selector(setFilter(_:)), keyEquivalent: "")
            item.target = self
            item.representedObject = name
            item.state = filterSetting == name ? .on : .off
            sub.addItem(item)
        }
        filterItem.submenu = sub
        menu.addItem(filterItem)

        let windowDays = activeWindowDays
        let windowLabel = windowDays == 0 ? "All time" : "Last \(windowDays) days"
        let windowItem = NSMenuItem(title: "Active window: \(windowLabel)", action: nil, keyEquivalent: "")
        let windowSub = NSMenu()
        for days in activeWindowOptions {
            let title = days == 0 ? "All time" : "Last \(days) days"
            let item = NSMenuItem(title: title, action: #selector(setActiveWindow(_:)), keyEquivalent: "")
            item.target = self
            item.tag = days
            item.state = windowDays == days ? .on : .off
            windowSub.addItem(item)
        }
        windowItem.submenu = windowSub
        menu.addItem(windowItem)
        menu.addItem(.separator())

        if shown.isEmpty {
            let empty = NSMenuItem(title: filter == allProjects ? "No commands queued" : "No commands queued for \(filter)", action: nil, keyEquivalent: "")
            empty.isEnabled = false
            menu.addItem(empty)
        }
        let curPeriod = currentPeriod()
        let groups = store.groups
        for row in shown.suffix(menuLimit).reversed() {
            let (cmd, note) = (row.displayCmd, displayCommand(row.note))
            let waitTag = activeWaiters[row.id] != nil ? "⏳ " : ""
            let riskTag = row.risk == .danger ? "⚠ " : ""
            let prefix = "\(waitTag)\(riskTag)\(row.displayLabel(currentPeriod: curPeriod))  " + (filter == allProjects ? "[\(displayCommand(row.project))]  " : "")
            let blocker = groups.blocker(for: row)

            let item = NSMenuItem(title: prefix + preview(cmd), action: #selector(copyMenuClip(_:)), keyEquivalent: "")
            item.target = self
            item.tag = row.id
            item.representedObject = row
            item.isEnabled = row.available && blocker == nil
            item.state = row.copied ? .on : .off
            let when = row.age == "now" ? "just now" : row.age + " ago"
            let blockText = blocker.map { "Waiting for \($0.displayLabel(currentPeriod: curPeriod))" } ?? ""
            let waitSub = activeWaiters[row.id].map { $0.label } ?? ""
            if #available(macOS 14.4, *) {
                item.subtitle = [row.machine.map { "on \($0)" } ?? "", waitSub, blockText, row.status.capitalized, when, row.context, note]
                    .filter { !$0.isEmpty }
                    .joined(separator: " · ")
            }
            let refLine = row.shortID.map { "\($0) (@\(row.id))" } ?? "#\(row.displayID) (@\(row.id))"
            item.toolTip = refLine + "\n\n" + (note.isEmpty ? "" : note + "\n\n") + cmd + "\n\nQueued " + when
            item.view = CopyMenuRow(item: item) { [weak self] in self?.copyMenuClip($0) }
            menu.addItem(item)

            let alt = NSMenuItem(title: "Archive: " + preview(cmd), action: #selector(archiveClip(_:)), keyEquivalent: "")
            alt.target = self
            alt.tag = row.id
            alt.representedObject = row
            alt.isAlternate = true
            alt.keyEquivalentModifierMask = .option
            menu.addItem(alt)
        }

        menu.addItem(.separator())
        for warn in hotkeyWarnings {
            let w = NSMenuItem(title: "⚠ \(warn)", action: nil, keyEquivalent: "")
            w.isEnabled = false
            menu.addItem(w)
        }
        addAction("Open picker  (⌘⇧C)", #selector(openPicker))
        addAction("Copy newest  (⌃⌥C)", #selector(copyNewestAction))
        let toastItem = NSMenuItem(title: "Toast on new commands", action: #selector(toggleToasts), keyEquivalent: "")
        toastItem.target = self
        toastItem.state = toastsEnabled ? .on : .off
        menu.addItem(toastItem)
        let jumpItem = NSMenuItem(title: "Jump to terminal on toast clicks and Herdr copies", action: #selector(toggleJump), keyEquivalent: "")
        jumpItem.target = self
        jumpItem.state = jumpEnabled ? .on : .off
        menu.addItem(jumpItem)
        menu.addItem(.separator())
        addAction("Archive copied", #selector(archiveShown(_:)), rows: shown.filter(\.copied))
        addAction("Archive all shown", #selector(archiveShown(_:)), rows: shown)
        let undo = NSMenuItem(title: "Undo last archive", action: #selector(undoLastArchive), keyEquivalent: "")
        undo.target = self
        undo.isEnabled = !store.undoIDs.isEmpty
        menu.addItem(undo)
        addAction("Open log file", #selector(openLog))
        menu.addItem(.separator())
        addAction("Quit Agent Clip", #selector(quit))
    }

    func addAction(_ title: String, _ sel: Selector, rows: [ClipRow]? = nil) {
        let item = NSMenuItem(title: title, action: sel, keyEquivalent: "")
        item.representedObject = rows
        item.target = self
        menu.addItem(item)
    }

    @objc func setFilter(_ sender: NSMenuItem) {
        filterSetting = (sender.representedObject as? String) ?? autoProject
    }

    @objc func setActiveWindow(_ sender: NSMenuItem) {
        activeWindowDays = sender.tag
    }

    @objc func copyMenuClip(_ sender: NSMenuItem) {
        guard let row = sender.representedObject as? ClipRow else { return }
        if let cmd = store.copy(row.id, reviewed: row) { confirmCopy(row.id, cmd) }
    }

    @objc func openPicker() { DispatchQueue.main.async { self.togglePicker() } }
    @objc func copyNewestAction() { copyNewest() }
    @objc func toggleJump() { jumpEnabled.toggle() }
    @objc func toggleToasts() {
        toastsEnabled.toggle()
        if !toastsEnabled { clearToastQueue() }
    }

    func archive(_ ids: Set<Int>) {
        guard !ids.isEmpty else { return }
        store.perform(.archive, ids: ids)
    }

    @objc func archiveClip(_ sender: NSMenuItem) {
        guard let row = sender.representedObject as? ClipRow else { return }
        store.perform(.archive, ids: [row.id], reviewed: row)
    }
    @objc func archiveShown(_ sender: NSMenuItem) {
        guard let offered = sender.representedObject as? [ClipRow],
              offered.allSatisfy({ row in store.row(for: row.id).map { row.matchesReview($0.record) } == true }) else {
            reportStoreError(StoreError(message: "The displayed clips changed. Open the menu again."))
            return
        }
        archive(Set(offered.map(\.id)))
    }
    @objc func undoLastArchive() { store.undoArchive() }
    @objc func openLog() { NSWorkspace.shared.open(storeURL) }
    @objc func quit() { NSApp.terminate(nil) }
}

// A menu bar app has no default Edit menu. Route ordinary text editing
// shortcuts through the first responder in the search field and preview.
func applicationMenu() -> NSMenu {
    let menu = NSMenu()
    let appMenu = NSMenu(title: "Agent Clip")
    appMenu.addItem(withTitle: "Quit Agent Clip", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q")
    menu.addItem(withTitle: "Agent Clip", action: nil, keyEquivalent: "").submenu = appMenu
    let edit = NSMenu(title: "Edit")
    edit.addItem(withTitle: "Undo", action: Selector(("undo:")), keyEquivalent: "z")
    edit.addItem(withTitle: "Redo", action: Selector(("redo:")), keyEquivalent: "z").keyEquivalentModifierMask = [.command, .shift]
    edit.addItem(.separator())
    edit.addItem(withTitle: "Cut", action: #selector(NSText.cut(_:)), keyEquivalent: "x")
    edit.addItem(withTitle: "Copy", action: #selector(NSText.copy(_:)), keyEquivalent: "c")
    edit.addItem(withTitle: "Paste", action: #selector(NSText.paste(_:)), keyEquivalent: "v")
    edit.addItem(withTitle: "Select All", action: #selector(NSText.selectAll(_:)), keyEquivalent: "a")
    menu.addItem(withTitle: "Edit", action: nil, keyEquivalent: "").submenu = edit
    return menu
}

let app = NSApplication.shared
app.setActivationPolicy(.accessory)
app.mainMenu = applicationMenu()
let delegate = AppDelegate()
app.delegate = delegate
app.run()
