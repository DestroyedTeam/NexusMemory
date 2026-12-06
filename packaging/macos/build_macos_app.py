#!/usr/bin/env python3
"""Build a native, self-contained macOS `Nexus Memory System.app` bundle + optional `.dmg` installer.

Bundles:
- `Contents/MacOS/nexus-memory-system-app`: Compiled native Swift AppKit + `NSStatusBar` Menu Bar Tray + `WKWebView`
  macOS binary (dark unified full-size titlebar, native `NSOpenPanel` picker, native `⌘Q/⌘W/⌘M` menus,
  live management of embedded `nexus-memory-systemd` (`nmsd`) + hardened `127.0.0.1` Rust Control Center,
  switchable to offline migration console, plus `--self-test`, `--nms ...`, `--nexus-memory-system ...`,
  and `--cli ...` zero-GUI passthrough).
- `Contents/Resources/bin/{nexus-memory-system,nms,nexus-memory-systemd,nmsd,nms-hook,nms-acp-proxy,nms-mcp-broker}`:
  Native Rust `nexus-memory-system-core` release binaries.
- `Contents/Resources/sdk/`: Declarative Adapter SDK JSON Schema & reference manifest.
- `Contents/Resources/AppIcon.icns`: High-res Obsidian Neural macOS app icon (generated via `iconutil`).
- `Contents/Resources/app/nexus_memory/`: Self-contained pure-stdlib Python fallback migration engine.
- `Contents/Resources/backend_entry.py`: Self-test, CLI, and Python desktop backend entrypoint.
- Signs embedded Rust binaries and `.app` with Developer ID (`--sign-identity` / `NMS_MACOS_SIGN_IDENTITY`)
  or clean ad-hoc `codesign --force --deep --sign -` for local macOS execution.
- Optional `--dmg` creates a mountable `Nexus-Memory-System-macOS-<arch>.dmg` with `/Applications` link + SHA-256.
"""

from __future__ import annotations

import argparse
import hashlib
import math
import os
import platform
import plistlib
import shutil
import stat
import struct
import subprocess
import sys
import tempfile
import zlib
from pathlib import Path

RUST_BINARIES = (
    "nexus-memory-system",
    "nms",
    "nexus-memory-systemd",
    "nmsd",
    "nms-hook",
    "nms-acp-proxy",
    "nms-mcp-broker",
)

SWIFT_HOST_SRC = r"""
import Cocoa
import WebKit
import Darwin

final class DraggableWindow: NSWindow {
    var lastLeftMouseDown: NSEvent?
    var sidebarWidth: CGFloat = 254
    var isControlCenter: Bool = true

    override func sendEvent(_ event: NSEvent) {
        if event.type == .leftMouseDown {
            lastLeftMouseDown = event
            if let content = self.contentView {
                let pt = content.convert(event.locationInWindow, from: nil)
                let topY = content.bounds.height - pt.y
                // Direct native drag on left sidebar header strip (x >= 78 preserves traffic lights!)
                if isControlCenter && content.bounds.width > 900 && pt.x >= 78 && pt.x <= sidebarWidth && topY >= 0 && topY <= 54 {
                    if event.clickCount == 2 {
                        self.performZoom(nil)
                        return
                    }
                    self.performDrag(with: event)
                    return
                }
            }
        }
        super.sendEvent(event)
    }
}

final class AppDelegate: NSObject, NSApplicationDelegate, WKScriptMessageHandler, WKNavigationDelegate, NSWindowDelegate {
    var window: DraggableWindow?
    var webView: WKWebView?
    var sidebarGlassView: NSView?
    var appearanceObservation: NSKeyValueObservation?
    var isLiquidGlassActive: Bool = false
    var isControlCenterMode: Bool = true
    var statusItem: NSStatusItem?
    var daemonStatusItem: NSMenuItem?
    var daemonProcess: Process?
    var dashboardProcess: Process?
    var pythonBackendProcess: Process?
    var liveDashboardURL: URL?
    var migrationConsoleURL: URL?
    var pendingOpenAbout: Bool = false

    private var resourcesDir: String {
        Bundle.main.resourcePath ?? ((CommandLine.arguments[0] as NSString).deletingLastPathComponent + "/../Resources")
    }

    private func embeddedRustBin(_ name: String) -> String? {
        let p = (resourcesDir as NSString).appendingPathComponent("bin/\(name)")
        return FileManager.default.isExecutableFile(atPath: p) ? p : nil
    }

    private func freeLoopbackPort() -> UInt16 {
        let fd = socket(AF_INET, SOCK_STREAM, 0)
        if fd < 0 { return 17333 }
        defer { close(fd) }
        var addr = sockaddr_in()
        addr.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        addr.sin_family = sa_family_t(AF_INET)
        addr.sin_port = 0
        addr.sin_addr = in_addr(s_addr: inet_addr("127.0.0.1"))
        let ok = withUnsafePointer(to: &addr) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.bind(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size)) == 0
            }
        }
        if !ok { return 17333 }
        var outAddr = sockaddr_in()
        var outLen = socklen_t(MemoryLayout<sockaddr_in>.size)
        let got = withUnsafeMutablePointer(to: &outAddr) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                getsockname(fd, $0, &outLen) == 0
            }
        }
        return got ? UInt16(bigEndian: outAddr.sin_port) : 17333
    }

    private func randomTokenHex() -> String {
        var bytes = [UInt8](repeating: 0, count: 16)
        for i in 0..<bytes.count {
            bytes[i] = UInt8.random(in: 0...255)
        }
        return bytes.map { String(format: "%02x", $0) }.joined()
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        setupMainMenu()
        setupStatusBarMenu()
        startEmbeddedRustDaemonIfAvailable()
        if startLiveRustDashboard() {
            return
        }
        startPythonMigrationConsole()
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        // Keep running cleanly in macOS Menu Bar tray when the window is closed!
        return false
    }

    func applicationWillTerminate(_ notification: Notification) {
        for proc in [dashboardProcess, daemonProcess, pythonBackendProcess] {
            if let p = proc, p.isRunning {
                p.terminate()
            }
        }
    }

    private func setupMainMenu() {
        let mainMenu = NSMenu()
        let appItem = NSMenuItem()
        mainMenu.addItem(appItem)
        let appMenu = NSMenu()
        let aboutMenuItem = NSMenuItem(title: "About Nexus Memory System", action: #selector(openAboutView), keyEquivalent: "")
        aboutMenuItem.target = self
        appMenu.addItem(aboutMenuItem)
        appMenu.addItem(NSMenuItem.separator())
        appMenu.addItem(NSMenuItem(title: "Open Live Control Center", action: #selector(openLiveControlCenter), keyEquivalent: "1"))
        appMenu.addItem(NSMenuItem(title: "Open Offline Migration Console", action: #selector(openOfflineMigrationConsole), keyEquivalent: "2"))
        appMenu.addItem(NSMenuItem.separator())
        appMenu.addItem(NSMenuItem(title: "Quit Nexus Memory System", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q"))
        appItem.submenu = appMenu

        let editItem = NSMenuItem()
        mainMenu.addItem(editItem)
        let editMenu = NSMenu(title: "Edit")
        editMenu.addItem(NSMenuItem(title: "Cut", action: #selector(NSText.cut(_:)), keyEquivalent: "x"))
        editMenu.addItem(NSMenuItem(title: "Copy", action: #selector(NSText.copy(_:)), keyEquivalent: "c"))
        editMenu.addItem(NSMenuItem(title: "Paste", action: #selector(NSText.paste(_:)), keyEquivalent: "v"))
        editMenu.addItem(NSMenuItem(title: "Select All", action: #selector(NSText.selectAll(_:)), keyEquivalent: "a"))
        editItem.submenu = editMenu

        let winItem = NSMenuItem()
        mainMenu.addItem(winItem)
        let winMenu = NSMenu(title: "Window")
        winMenu.addItem(NSMenuItem(title: "Close", action: #selector(NSWindow.performClose(_:)), keyEquivalent: "w"))
        winMenu.addItem(NSMenuItem(title: "Minimize", action: #selector(NSWindow.performMiniaturize(_:)), keyEquivalent: "m"))
        winItem.submenu = winMenu

        NSApp.mainMenu = mainMenu
    }

    private func setupStatusBarMenu() {
        let item = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
        item.button?.title = "NMS"
        item.button?.toolTip = "Nexus Memory System — Live Substrate"
        let menu = NSMenu()
        let statusEntry = NSMenuItem(title: "Daemon: Starting…", action: nil, keyEquivalent: "")
        statusEntry.isEnabled = false
        menu.addItem(statusEntry)
        self.daemonStatusItem = statusEntry
        menu.addItem(NSMenuItem.separator())

        let openLive = NSMenuItem(title: "Open Live Control Center", action: #selector(openLiveControlCenter), keyEquivalent: "")
        openLive.target = self
        menu.addItem(openLive)

        let openMig = NSMenuItem(title: "Open Offline Migration Console", action: #selector(openOfflineMigrationConsole), keyEquivalent: "")
        openMig.target = self
        menu.addItem(openMig)

        let restartDaemon = NSMenuItem(title: "Restart nmsd Daemon", action: #selector(restartEmbeddedDaemon), keyEquivalent: "")
        restartDaemon.target = self
        menu.addItem(restartDaemon)

        let aboutTrayItem = NSMenuItem(title: "About Nexus Memory System", action: #selector(openAboutView), keyEquivalent: "")
        aboutTrayItem.target = self
        menu.addItem(aboutTrayItem)

        menu.addItem(NSMenuItem.separator())
        let quitItem = NSMenuItem(title: "Quit Nexus Memory System", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q")
        menu.addItem(quitItem)
        item.menu = menu
        self.statusItem = item
    }

    private func updateDaemonBadge() {
        let running = daemonProcess?.isRunning == true
        daemonStatusItem?.title = running ? "Daemon: Running (nmsd)" : "Daemon: Stopped"
        statusItem?.button?.title = running ? "NMS●" : "NMS○"
    }

    private func startEmbeddedRustDaemonIfAvailable() {
        guard let nmsdBin = embeddedRustBin("nexus-memory-systemd") else {
            updateDaemonBadge()
            return
        }
        if let existing = daemonProcess, existing.isRunning {
            updateDaemonBadge()
            return
        }
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: nmsdBin)
        proc.arguments = ["--watch-interval-ms", "1000", "--eager-sync"]
        proc.standardOutput = FileHandle.nullDevice
        proc.standardError = FileHandle.nullDevice
        proc.terminationHandler = { [weak self] _ in
            DispatchQueue.main.async { self?.updateDaemonBadge() }
        }
        do {
            try proc.run()
            self.daemonProcess = proc
        } catch {
            self.daemonProcess = nil
        }
        updateDaemonBadge()
    }

    private func waitPortReady(_ port: UInt16, timeoutSec: Double) -> Bool {
        let deadline = Date().addingTimeInterval(timeoutSec)
        while Date() < deadline {
            let fd = socket(AF_INET, SOCK_STREAM, 0)
            if fd >= 0 {
                var addr = sockaddr_in()
                addr.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
                addr.sin_family = sa_family_t(AF_INET)
                addr.sin_port = port.bigEndian
                addr.sin_addr = in_addr(s_addr: inet_addr("127.0.0.1"))
                let connected = withUnsafePointer(to: &addr) {
                    $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                        Darwin.connect(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size)) == 0
                    }
                }
                close(fd)
                if connected { return true }
            }
            Thread.sleep(forTimeInterval: 0.08)
        }
        return false
    }

    @discardableResult
    private func startLiveRustDashboard() -> Bool {
        if let url = liveDashboardURL, dashboardProcess?.isRunning == true {
            showWindow(url: url, title: "Nexus Memory System — Live Control Center")
            return true
        }
        guard let nmsBin = embeddedRustBin("nexus-memory-system") else { return false }
        let port = freeLoopbackPort()
        let token = randomTokenHex()
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: nmsBin)
        proc.arguments = ["dashboard", "--port", "\(port)", "--token", token]
        proc.standardOutput = FileHandle.nullDevice
        proc.standardError = FileHandle.nullDevice
        do {
            try proc.run()
            self.dashboardProcess = proc
        } catch {
            return false
        }
        if !waitPortReady(port, timeoutSec: 5.0) {
            proc.terminate()
            self.dashboardProcess = nil
            return false
        }
        guard let url = URL(string: "http://127.0.0.1:\(port)/?token=\(token)") else { return false }
        self.liveDashboardURL = url
        showWindow(url: url, title: "Nexus Memory System — Live Control Center")
        return true
    }

    private func resolvePythonAndBackend() -> (String, String) {
        let backendScript = (resourcesDir as NSString).appendingPathComponent("backend_entry.py")
        let envPy = ProcessInfo.processInfo.environment["NEXUS_MEMORY_PYTHON"] ?? ""
        let candidates = [envPy, "__PYTHON_BIN__", "/opt/anaconda3/bin/python3", "/opt/homebrew/bin/python3", "/usr/bin/python3"]
        for c in candidates where !c.isEmpty {
            if FileManager.default.isExecutableFile(atPath: c) {
                return (c, backendScript)
            }
        }
        return ("/usr/bin/python3", backendScript)
    }

    private func startPythonMigrationConsole() {
        if let url = migrationConsoleURL, pythonBackendProcess?.isRunning == true {
            showWindow(url: url, title: "Nexus Memory — Offline Migration Console (v0.0.1)")
            return
        }
        let (pyBin, backendScript) = resolvePythonAndBackend()
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: pyBin)
        proc.arguments = [backendScript, "--server-only"]
        var env = ProcessInfo.processInfo.environment
        env["PYTHONDONTWRITEBYTECODE"] = "1"
        proc.environment = env

        let pipe = Pipe()
        proc.standardOutput = pipe
        proc.standardError = FileHandle.nullDevice

        do {
            try proc.run()
            self.pythonBackendProcess = proc
        } catch {
            showFatalAlert("无法启动 Nexus Memory 本地迁移引擎: \(error.localizedDescription)")
            return
        }

        let handle = pipe.fileHandleForReading
        var buffer = Data()
        var foundURL: String? = nil
        let deadline = Date().addingTimeInterval(8.0)
        while Date() < deadline {
            let chunk = handle.availableData
            if chunk.isEmpty { break }
            buffer.append(chunk)
            if let str = String(data: buffer, encoding: .utf8), let nl = str.firstIndex(of: "\n") {
                let firstLine = String(str[..<nl])
                if let d = firstLine.data(using: .utf8),
                   let obj = try? JSONSerialization.jsonObject(with: d) as? [String: Any],
                   let u = obj["url"] as? String {
                    foundURL = u
                    break
                }
            }
        }
        guard let urlStr = foundURL, let url = URL(string: urlStr) else {
            showFatalAlert("本地后端启动超时，请确认本机 Python 3.11+ 可用。")
            return
        }
        self.migrationConsoleURL = url
        showWindow(url: url, title: "Nexus Memory — Offline Migration Console (v0.0.1)")
    }

    private func isWindowDark(_ w: NSWindow) -> Bool {
        let best = w.effectiveAppearance.bestMatch(from: [.darkAqua, .aqua])
        return best == .darkAqua
    }

    private func syncGlassAndCanvasColors() {
        guard let w = window else { return }
        let dark = isWindowDark(w)
        // Unified window canvas matching CSS `--canvas` so the 10px floating glass margin has zero visual seam!
        w.backgroundColor = dark
            ? NSColor(srgbRed: 0.051, green: 0.067, blue: 0.102, alpha: 1.0)
            : NSColor(srgbRed: 0.957, green: 0.965, blue: 0.980, alpha: 1.0)
        #if compiler(>=6.2)
        if #available(macOS 26.0, *), let glass = sidebarGlassView as? NSGlassEffectView {
            glass.tintColor = dark
                ? NSColor(srgbRed: 0.075, green: 0.105, blue: 0.165, alpha: 0.62)
                : NSColor(srgbRed: 0.965, green: 0.978, blue: 1.0, alpha: 0.70)
        }
        #endif
    }

    private func makeSidebarGlassView(frame: NSRect) -> NSView {
        #if compiler(>=6.2)
        if #available(macOS 26.0, *) {
            let glass = NSGlassEffectView(frame: frame)
            glass.style = .regular
            glass.cornerRadius = 14
            self.isLiquidGlassActive = true
            return glass
        }
        #endif
        let vfx = NSVisualEffectView(frame: frame)
        vfx.material = .sidebar
        vfx.blendingMode = .behindWindow
        vfx.state = .followsWindowActiveState
        vfx.wantsLayer = true
        vfx.layer?.cornerRadius = 14
        vfx.layer?.masksToBounds = true
        self.isLiquidGlassActive = false
        return vfx
    }

    private func layoutSidebarGlass() {
        guard let content = window?.contentView, let glass = sidebarGlassView else { return }
        let b = content.bounds
        let show = isControlCenterMode && b.width > 900
        glass.isHidden = !show
        if show {
            glass.frame = NSRect(x: 10, y: 10, width: 234, height: max(0, b.height - 20))
        }
    }

    func windowDidResize(_ notification: Notification) {
        layoutSidebarGlass()
    }

    private func applyWindowAppearance(_ mode: String) {
        guard let w = window else { return }
        switch mode {
        case "light":
            w.appearance = NSAppearance(named: .aqua)
        case "dark":
            w.appearance = NSAppearance(named: .darkAqua)
        default:
            w.appearance = nil
        }
        syncGlassAndCanvasColors()
    }

    private func showWindow(url: URL, title: String) {
        isControlCenterMode = (liveDashboardURL != nil && url == liveDashboardURL)
        window?.isControlCenter = isControlCenterMode
        if window == nil {
            let rect = NSRect(x: 0, y: 0, width: 1260, height: 820)
            let style: NSWindow.StyleMask = [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView]
            let w = DraggableWindow(contentRect: rect, styleMask: style, backing: .buffered, defer: false)
            w.isControlCenter = isControlCenterMode
            w.title = title
            w.titleVisibility = .hidden
            w.titlebarAppearsTransparent = true
            w.isMovableByWindowBackground = true
            w.minSize = NSSize(width: 980, height: 640)
            w.appearance = nil
            w.delegate = self

            let tb = NSToolbar(identifier: NSToolbar.Identifier("nms.unified"))
            w.toolbar = tb
            if #available(macOS 11.0, *) {
                w.toolbarStyle = .unified
            }
            w.center()

            let content = w.contentView!
            let glass = makeSidebarGlassView(frame: NSRect(x: 10, y: 10, width: 234, height: max(0, content.bounds.height - 20)))
            content.addSubview(glass)
            self.sidebarGlassView = glass

            let cfg = WKWebViewConfiguration()
            cfg.userContentController.add(self, name: "nexusNative")
            let glassMode = self.isLiquidGlassActive ? "liquid-glass" : "vibrancy"
            let initJs = "document.documentElement.dataset.macosApp='true';document.documentElement.dataset.macosGlass='\(glassMode)';"
            cfg.userContentController.addUserScript(WKUserScript(source: initJs, injectionTime: .atDocumentStart, forMainFrameOnly: true))

            let wv = WKWebView(frame: content.bounds, configuration: cfg)
            wv.autoresizingMask = [.width, .height]
            wv.setValue(false, forKey: "drawsBackground")
            wv.navigationDelegate = self
            content.addSubview(wv)
            self.window = w
            self.webView = wv

            self.appearanceObservation = w.observe(\.effectiveAppearance, options: [.initial, .new]) { [weak self] _, _ in
                DispatchQueue.main.async {
                    self?.syncGlassAndCanvasColors()
                }
            }
            syncGlassAndCanvasColors()
        }
        layoutSidebarGlass()
        window?.title = title
        webView?.load(URLRequest(url: url))
        window?.makeKeyAndOrderFront(nil)
        NSApp.activate(ignoringOtherApps: true)
    }

    @objc private func openLiveControlCenter() {
        if !startLiveRustDashboard() {
            startPythonMigrationConsole()
        }
    }

    @objc private func openAboutView() {
        pendingOpenAbout = true
        if !startLiveRustDashboard() {
            let alert = NSAlert()
            alert.messageText = "Nexus Memory System"
            let ver = (Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String) ?? "1.x"
            alert.informativeText = "Version \(ver)\nBundle ID: io.nexusmemory.system.desktop\nCLI: nexus-memory-system / nms\nDaemon: nexus-memory-systemd / nmsd"
            alert.alertStyle = .informational
            alert.runModal()
            pendingOpenAbout = false
            return
        }
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.12) { [weak self] in
            self?.webView?.evaluateJavaScript("window.__nmsOpenAbout && window.__nmsOpenAbout();", completionHandler: nil)
        }
    }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        if pendingOpenAbout {
            pendingOpenAbout = false
            webView.evaluateJavaScript("window.__nmsOpenAbout && window.__nmsOpenAbout();", completionHandler: nil)
        }
    }

    @objc private func openOfflineMigrationConsole() {
        startPythonMigrationConsole()
    }

    @objc private func restartEmbeddedDaemon() {
        if let p = daemonProcess, p.isRunning {
            p.terminate()
            p.waitUntilExit()
        }
        daemonProcess = nil
        startEmbeddedRustDaemonIfAvailable()
    }

    func userContentController(_ userContentController: WKUserContentController, didReceive message: WKScriptMessage) {
        guard message.name == "nexusNative",
              let body = message.body as? [String: Any],
              let action = body["action"] as? String else { return }
        if action == "theme" {
            let mode = (body["mode"] as? String) ?? "system"
            applyWindowAppearance(mode)
            return
        }
        if action == "startDrag" {
            if let win = window, let ev = (win.lastLeftMouseDown ?? NSApp.currentEvent) {
                win.performDrag(with: ev)
            }
            return
        }
        if action == "toggleZoom" {
            window?.performZoom(nil)
            return
        }
        if action == "openExternal" {
            if let urlStr = body["url"] as? String,
               let url = URL(string: urlStr),
               let scheme = url.scheme?.lowercased(),
               (scheme == "https" || scheme == "http") {
                NSWorkspace.shared.open(url)
            }
            return
        }
        guard action == "pick", let win = window else { return }
        let mode = (body["mode"] as? String) ?? "file"
        let panel = NSOpenPanel()
        panel.canChooseFiles = (mode != "dir")
        panel.canChooseDirectories = (mode == "dir")
        panel.allowsMultipleSelection = false
        panel.beginSheetModal(for: win) { resp in
            let picked = (resp == .OK) ? (panel.url?.path ?? "") : ""
            if let encoded = try? JSONSerialization.data(withJSONObject: [picked]),
               let arrStr = String(data: encoded, encoding: .utf8) {
                self.webView?.evaluateJavaScript("window.__nexusNativePicked((\(arrStr))[0])", completionHandler: nil)
            }
        }
    }

    private func showFatalAlert(_ msg: String) {
        let alert = NSAlert()
        alert.messageText = "Nexus Memory System"
        alert.informativeText = msg
        alert.alertStyle = .critical
        alert.runModal()
    }
}

// Fast zero-GUI passthrough for `--nms`, `--nexus-memory-system`, `--self-test`, `--cli`, or flag arguments
let cliArgs = Array(CommandLine.arguments.dropFirst())
if let first = cliArgs.first {
    let resPath = Bundle.main.resourcePath ?? ((CommandLine.arguments[0] as NSString).deletingLastPathComponent + "/../Resources")
    if first == "--nms" || first == "--nexus-memory-system" {
        let nmsBin = (resPath as NSString).appendingPathComponent("bin/nexus-memory-system")
        if FileManager.default.isExecutableFile(atPath: nmsBin) {
            let p = Process()
            p.executableURL = URL(fileURLWithPath: nmsBin)
            p.arguments = Array(cliArgs.dropFirst())
            p.standardInput = FileHandle.standardInput
            p.standardOutput = FileHandle.standardOutput
            p.standardError = FileHandle.standardError
            try? p.run()
            p.waitUntilExit()
            exit(p.terminationStatus)
        } else {
            fputs("embedded Rust nexus-memory-system binary not found in bundle\n", stderr)
            exit(1)
        }
    }
    if first == "--self-test" || first == "--cli" || first.hasPrefix("-") {
        let backendScript = (resPath as NSString).appendingPathComponent("backend_entry.py")
        let envPy = ProcessInfo.processInfo.environment["NEXUS_MEMORY_PYTHON"] ?? ""
        let candidates = [envPy, "__PYTHON_BIN__", "/opt/anaconda3/bin/python3", "/opt/homebrew/bin/python3", "/usr/bin/python3"]
        let pyBin = candidates.first { !$0.isEmpty && FileManager.default.isExecutableFile(atPath: $0) } ?? "/usr/bin/python3"
        let p = Process()
        p.executableURL = URL(fileURLWithPath: pyBin)
        p.arguments = ["-B", backendScript] + cliArgs
        var env = ProcessInfo.processInfo.environment
        env["PYTHONDONTWRITEBYTECODE"] = "1"
        p.environment = env
        p.standardInput = FileHandle.standardInput
        p.standardOutput = FileHandle.standardOutput
        p.standardError = FileHandle.standardError
        try? p.run()
        p.waitUntilExit()
        exit(p.terminationStatus)
    }
}

let app = NSApplication.shared
app.setActivationPolicy(.regular)
let delegate = AppDelegate()
app.delegate = delegate
app.run()
"""

BACKEND_ENTRY_PY = """#!/usr/bin/env python3
from __future__ import annotations
import json, plistlib, subprocess, sys
from pathlib import Path

sys.dont_write_bytecode = True

RES_DIR = Path(__file__).resolve().parent
APP_DIR = RES_DIR / "app"
BIN_DIR = RES_DIR / "bin"
if APP_DIR.is_dir() and str(APP_DIR) not in sys.path:
    sys.path.insert(0, str(APP_DIR))

from nexus_memory import __version__
from nexus_memory.cli import main as cli_main
from nexus_memory.desktop_ui import launch_desktop


def _probe_rust_binaries() -> dict[str, object]:
    names = (
        "nexus-memory-system",
        "nms",
        "nexus-memory-systemd",
        "nmsd",
        "nms-hook",
        "nms-acp-proxy",
        "nms-mcp-broker",
    )
    versions: dict[str, str] = {}
    all_ok = True
    for name in names:
        bp = BIN_DIR / name
        if not bp.is_file():
            all_ok = False
            continue
        r = subprocess.run([str(bp), "--version"], capture_output=True, text=True, timeout=5)
        if r.returncode == 0:
            versions[name] = r.stdout.strip()
        else:
            all_ok = False
    return {
        "bundled": len(versions) == len(names) and all_ok,
        "bin_dir": str(BIN_DIR),
        "binaries": versions,
    }


def _bundle_version() -> str:
    plist_path = RES_DIR.parent / "Info.plist"
    if plist_path.is_file():
        try:
            with plist_path.open("rb") as fh:
                data = plistlib.load(fh)
            ver = str(data.get("CFBundleShortVersionString") or "").strip()
            if ver:
                return ver
        except Exception:
            pass
    return __version__


def main() -> int:
    args = sys.argv[1:]
    if args and args[0] == "--self-test":
        rust_info = _probe_rust_binaries()
        print(json.dumps({
            "app": "Nexus Memory System.app",
            "version": _bundle_version(),
            "python_engine_version": __version__,
            "ui_engine": "Native Swift AppKit + NSStatusBar Menu Bar + WKWebView (Nexus Memory System Live Control Center)",
            "bundled_package_dir": str(APP_DIR),
            "rust_core": rust_info,
            "sdk_schema_bundled": (RES_DIR / "sdk" / "nexus.adapter.v1.schema.json").is_file(),
            "self_test": "ok",
        }, ensure_ascii=False))
        return 0
    if args and args[0] == "--cli":
        return cli_main(args[1:])
    if args and args[0] != "--server-only" and not args[0].startswith("--port"):
        return cli_main(args)
    return launch_desktop(args)


if __name__ == "__main__":
    raise SystemExit(main())
"""


def _write_png_rgba(path: Path, size: int, pixels: bytearray) -> None:
    def chunk(ctype: bytes, data: bytes) -> bytes:
        c = ctype + data
        return struct.pack(">I", len(data)) + c + struct.pack(">I", zlib.crc32(c) & 0xFFFFFFFF)

    raw = bytearray()
    stride = size * 4
    for y in range(size):
        raw.append(0)
        raw.extend(pixels[y * stride : (y + 1) * stride])
    ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", zlib.compress(bytes(raw), 6)) + chunk(b"IEND", b"")
    path.write_bytes(png)


def _generate_icns(dst_icns: Path) -> bool:
    """Generate a crisp Obsidian Neural macOS .icns icon using pure Python + sips/iconutil."""
    if not shutil.which("sips") or not shutil.which("iconutil"):
        return False
    size = 512
    buf = bytearray(size * size * 4)
    cx = cy = size / 2.0
    nodes = [(size * 0.31, size * 0.35), (size * 0.69, size * 0.35), (size * 0.50, size * 0.69)]
    edges = [(nodes[0], nodes[1]), (nodes[0], nodes[2]), (nodes[1], nodes[2])]

    def dist_seg(px: float, py: float, a: tuple[float, float], b: tuple[float, float]) -> float:
        vx, vy = b[0] - a[0], b[1] - a[1]
        wx, wy = px - a[0], py - a[1]
        c1 = wx * vx + wy * vy
        if c1 <= 0:
            return math.hypot(px - a[0], py - a[1])
        c2 = vx * vx + vy * vy
        if c2 <= c1:
            return math.hypot(px - b[0], py - b[1])
        t = c1 / c2
        return math.hypot(px - (a[0] + t * vx), py - (a[1] + t * vy))

    pad = size * 0.08
    rad = size * 0.21
    for y in range(size):
        for x in range(size):
            dx = max(abs(x - cx) - (size / 2.0 - pad - rad), 0.0)
            dy = max(abs(y - cy) - (size / 2.0 - pad - rad), 0.0)
            sd = math.hypot(dx, dy) - rad
            if sd > 1.5:
                continue
            alpha = max(0.0, min(1.0, 1.0 - sd))
            u, v = x / size, y / size
            r = 10 + 16 * u + 22 * (1.0 - v)
            g = 15 + 22 * (1.0 - v) + 12 * u
            b = 28 + 44 * u + 32 * (1.0 - v)

            ring = abs(sd + 4.0)
            if ring < 5.0:
                gl = (1.0 - ring / 5.0) * 0.55
                r += 56 * gl
                g += 189 * gl
                b += 248 * gl

            for a, bpt in edges:
                d = dist_seg(x, y, a, bpt)
                if d < 18.0:
                    w = max(0.0, 1.0 - d / 18.0) ** 2
                    r += 75 * w
                    g += 175 * w
                    b += 255 * w
                if d < 7.5:
                    r, g, b = 220, 245, 255

            for nx, ny in nodes:
                dn = math.hypot(x - nx, y - ny)
                if dn < 46.0:
                    w = max(0.0, 1.0 - dn / 46.0) ** 1.8
                    r += 56 * w
                    g += 189 * w
                    b += 248 * w
                if dn < 24.0:
                    r, g, b = 56, 189, 248
                if dn < 13.0:
                    r, g, b = 245, 250, 255

            off = (y * size + x) * 4
            buf[off] = min(255, int(r))
            buf[off + 1] = min(255, int(g))
            buf[off + 2] = min(255, int(b))
            buf[off + 3] = min(255, int(alpha * 255))

    with tempfile.TemporaryDirectory(prefix="nexus_icns_") as td:
        tdir = Path(td)
        base_png = tdir / "base_512.png"
        _write_png_rgba(base_png, size, buf)
        iconset = tdir / "AppIcon.iconset"
        iconset.mkdir()
        for px, name in [
            (16, "icon_16x16.png"),
            (32, "icon_16x16@2x.png"),
            (32, "icon_32x32.png"),
            (64, "icon_32x32@2x.png"),
            (128, "icon_128x128.png"),
            (256, "icon_128x128@2x.png"),
            (256, "icon_256x256.png"),
            (512, "icon_256x256@2x.png"),
            (512, "icon_512x512.png"),
        ]:
            subprocess.run(["sips", "-z", str(px), str(px), str(base_png), "--out", str(iconset / name)], check=True, capture_output=True)
        res = subprocess.run(["iconutil", "-c", "icns", str(iconset), "-o", str(dst_icns)], capture_output=True)
        return res.returncode == 0 and dst_icns.is_file()


def _resolve_rust_bin_dir(repo_root: Path, explicit: Path | None, skip_rust: bool) -> Path | None:
    if skip_rust:
        return None
    cand = explicit or (
        repo_root / "crates" / "nexus-memory-system-core" / "target" / "release"
    )
    if cand.is_dir() and all((cand / b).is_file() for b in RUST_BINARIES):
        return cand
    cargo = shutil.which("cargo")
    manifest = repo_root / "crates" / "nexus-memory-system-core" / "Cargo.toml"
    if cargo and manifest.is_file():
        subprocess.run(
            [cargo, "build", "--offline", "--release", "--manifest-path", str(manifest)],
            check=True,
        )
        if cand.is_dir() and all((cand / b).is_file() for b in RUST_BINARIES):
            return cand
    return None


def _read_rust_version(repo_root: Path) -> str:
    cargo_toml = repo_root / "crates" / "nexus-memory-system-core" / "Cargo.toml"
    if cargo_toml.is_file():
        for line in cargo_toml.read_text(encoding="utf-8").splitlines():
            s = line.strip()
            if s.startswith("version ="):
                return s.split("=", 1)[1].strip().strip('"')
    return "1.0.0"


def build_macos_app(
    repo_root: Path,
    out_dir: Path,
    *,
    adhoc_sign: bool = True,
    sign_identity: str | None = None,
    rust_bin_dir: Path | None = None,
    skip_rust: bool = False,
) -> Path:
    app_path = out_dir / "Nexus Memory System.app"
    if app_path.exists():
        shutil.rmtree(app_path)

    contents = app_path / "Contents"
    macos_dir = contents / "MacOS"
    res_dir = contents / "Resources"
    bin_dir = res_dir / "bin"
    sdk_dir = res_dir / "sdk"
    pkg_dst = res_dir / "app" / "nexus_memory"
    for d in (macos_dir, res_dir, bin_dir, sdk_dir):
        d.mkdir(parents=True, exist_ok=True)

    # 1. Copy pure-stdlib Python v0.0.1 fallback migration engine
    shutil.copytree(
        repo_root / "src" / "nexus_memory",
        pkg_dst,
        ignore=shutil.ignore_patterns("__pycache__", "*.pyc"),
    )

    # 2. Bundle compiled Rust nexus-core v1.0.0 binaries (5 binaries)
    resolved_rust = _resolve_rust_bin_dir(repo_root, rust_bin_dir, skip_rust)
    if resolved_rust is not None:
        for bname in RUST_BINARIES:
            dst = bin_dir / bname
            shutil.copy2(resolved_rust / bname, dst)
            dst.chmod(0o755)

    # 3. Bundle open Adapter SDK schema & reference example
    schema_src = repo_root / "schemas" / "nexus.adapter.v1.schema.json"
    if schema_src.is_file():
        shutil.copy2(schema_src, sdk_dir / schema_src.name)
    examples_src = repo_root / "examples" / "adapters"
    if examples_src.is_dir():
        shutil.copytree(examples_src, sdk_dir / "examples")

    # 4. Write backend_entry.py
    backend_py = res_dir / "backend_entry.py"
    backend_py.write_text(BACKEND_ENTRY_PY, encoding="utf-8")
    backend_py.chmod(0o755)

    # 5. Generate custom macOS AppIcon.icns
    has_icon = _generate_icns(res_dir / "AppIcon.icns")

    # 6. Compile native Swift AppKit + NSStatusBar + WKWebView binary
    bin_path = macos_dir / "nexus-memory-system-app"
    swiftc = shutil.which("swiftc")
    if sys.platform == "darwin" and swiftc:
        with tempfile.TemporaryDirectory(prefix="nms_swift_") as td:
            src_file = Path(td) / "main.swift"
            src_file.write_text(SWIFT_HOST_SRC.replace("__PYTHON_BIN__", sys.executable), encoding="utf-8")
            subprocess.run(
                [swiftc, "-O", str(src_file), "-o", str(bin_path), "-framework", "Cocoa", "-framework", "WebKit"],
                check=True,
            )
    else:
        bin_script = f'#!/usr/bin/env sh\nset -eu\nDIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)\nexec env PYTHONDONTWRITEBYTECODE=1 "{sys.executable}" "$DIR/../Resources/backend_entry.py" "$@"\n'
        bin_path.write_text(bin_script, encoding="utf-8")
    bin_path.chmod(bin_path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)

    app_version = _read_rust_version(repo_root)

    # 7. Write Info.plist
    plist_data = {
        "CFBundleName": "Nexus Memory System",
        "CFBundleDisplayName": "Nexus Memory System",
        "CFBundleIdentifier": "io.nexusmemory.system.desktop",
        "CFBundleVersion": app_version,
        "CFBundleShortVersionString": app_version,
        "CFBundlePackageType": "APPL",
        "CFBundleExecutable": "nexus-memory-system-app",
        "LSMinimumSystemVersion": "13.0",
        "NSHighResolutionCapable": True,
        "LSApplicationCategoryType": "public.app-category.developer-tools",
        **({"CFBundleIconFile": "AppIcon"} if has_icon else {}),
    }
    with (contents / "Info.plist").open("wb") as pf:
        plistlib.dump(plist_data, pf)

    # 8. Sign embedded binaries & .app bundle (Developer ID hardened runtime if provided, else ad-hoc)
    identity = (
        sign_identity
        or os.environ.get("NMS_MACOS_SIGN_IDENTITY", "").strip()
        or os.environ.get("NEXUS_MACOS_SIGN_IDENTITY", "").strip()
    )
    if (adhoc_sign or identity) and sys.platform == "darwin" and shutil.which("codesign"):
        sign_id = identity if identity else "-"
        extra = ["--options", "runtime", "--timestamp"] if identity else []
        for bname in RUST_BINARIES:
            bp = bin_dir / bname
            if bp.is_file():
                subprocess.run(
                    ["codesign", "--force", "--sign", sign_id, *extra, str(bp)],
                    check=True,
                    capture_output=True,
                )
        subprocess.run(
            ["codesign", "--force", "--deep", "--sign", sign_id, *extra, str(app_path)],
            check=True,
            capture_output=True,
        )

    return app_path


def build_macos_dmg(app_path: Path, out_dir: Path, *, sign_identity: str | None = None) -> Path:
    """Create a compressed, mountable macOS `.dmg` installer image containing `Nexus Memory System.app` + `/Applications`."""
    if not shutil.which("hdiutil"):
        raise RuntimeError("hdiutil is required on macOS to build .dmg images")
    arch = platform.machine().lower()
    dmg_name = f"Nexus-Memory-System-macOS-{arch}.dmg"
    dmg_path = out_dir / dmg_name
    if dmg_path.exists():
        dmg_path.unlink()

    with tempfile.TemporaryDirectory(prefix="nms_dmg_") as td:
        stage = Path(td) / "stage"
        stage.mkdir()
        shutil.copytree(app_path, stage / app_path.name, symlinks=True)
        os.symlink("/Applications", stage / "Applications")
        (stage / "INSTALL.txt").write_text(
            "Nexus Memory System (Rust Live Engine + Offline Migration Fallback)\n"
            "====================================================================\n"
            "1. Drag 'Nexus Memory System.app' into 'Applications'.\n"
            "2. Launch Nexus Memory System from Applications (runs in Menu Bar + Live Control Center).\n"
            "3. Zero-downtime onboard: Nexus Memory System.app/Contents/MacOS/nexus-memory-system-app --nms onboard --home \"$HOME\"\n"
            "4. Lossless detach (never deletes user history): --nms detach --restore-configs\n",
            encoding="utf-8",
        )
        subprocess.run(
            [
                "hdiutil",
                "create",
                "-volname",
                "Nexus Memory System",
                "-srcfolder",
                str(stage),
                "-ov",
                "-format",
                "UDZO",
                str(dmg_path),
            ],
            check=True,
            capture_output=True,
        )

    identity = (
        sign_identity
        or os.environ.get("NMS_MACOS_SIGN_IDENTITY", "").strip()
        or os.environ.get("NEXUS_MACOS_SIGN_IDENTITY", "").strip()
    )
    if identity and shutil.which("codesign"):
        subprocess.run(
            ["codesign", "--force", "--sign", identity, "--timestamp", str(dmg_path)],
            check=True,
            capture_output=True,
        )

    digest = hashlib.sha256(dmg_path.read_bytes()).hexdigest()
    (out_dir / "SHA256SUMS-macos-dmg.txt").write_text(f"{digest}  {dmg_name}\n", encoding="utf-8")
    return dmg_path


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Build native macOS Nexus Memory System.app bundle + optional .dmg"
    )
    parser.add_argument("--out-dir", type=Path, default=Path(__file__).resolve().parents[2] / "dist")
    parser.add_argument("--rust-bin-dir", type=Path, default=None)
    parser.add_argument("--skip-rust", action="store_true")
    parser.add_argument("--no-sign", action="store_true")
    parser.add_argument("--sign-identity", type=str, default=None)
    parser.add_argument("--dmg", action="store_true", help="Also build a mountable macOS .dmg installer image")
    args = parser.parse_args()
    repo_root = Path(__file__).resolve().parents[2]
    out_dir = args.out_dir.expanduser().resolve()
    app = build_macos_app(
        repo_root,
        out_dir,
        adhoc_sign=not args.no_sign,
        sign_identity=args.sign_identity,
        rust_bin_dir=args.rust_bin_dir,
        skip_rust=args.skip_rust,
    )
    print(f"Built native macOS app bundle: {app}")
    if args.dmg:
        dmg = build_macos_dmg(app, out_dir, sign_identity=args.sign_identity)
        print(f"Built macOS DMG image: {dmg} ({dmg.stat().st_size} bytes)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
