import AppKit
import WebKit

final class Probe: NSObject, WKNavigationDelegate, WKScriptMessageHandlerWithReply {
    let window = NSWindow(contentRect: NSRect(x: 150, y: 150, width: 400, height: 260),
        styleMask: [.titled], backing: .buffered, defer: false)
    var page: WKWebView!
    let capability = "native-cite-fixture"

    func start(script: String) {
        let config = WKWebViewConfiguration()
        config.websiteDataStore = .nonPersistent()
        let controller = config.userContentController
        controller.addScriptMessageHandler(self, contentWorld: .page, name: "octara")
        controller.addUserScript(WKUserScript(source: script.replacingOccurrences(
            of: "__OCTOII_BROWSER_CAPABILITY__", with: "\"\(capability)\""),
            injectionTime: .atDocumentStart, forMainFrameOnly: true))
        page = WKWebView(frame: window.contentView!.bounds, configuration: config)
        page.navigationDelegate = self
        window.contentView = page
        window.title = "Octoii Browser Cite Fixture"
        window.makeKeyAndOrderFront(nil)
        NSApp.activate()
        page.loadHTMLString("""
            <!doctype html>
            <button id='sample' style='position:fixed;left:0;top:0;width:100%;height:100%;font-size:18px'>
            Cite fixture element</button>
            """, baseURL: nil)
    }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        let js = """
        window.__octoiiBrowserDispatch("\(capability)", {kind:"cite", id:"fixture"});
        """
        webView.evaluateJavaScript(js) { _, error in
            if let error { fputs("\(error)\n", stderr); exit(1) }
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.1) {
                let point = NSPoint(x: 100, y: 100)
                for event in [NSEvent.EventType.leftMouseDown, .leftMouseUp] {
                    let click = NSEvent.mouseEvent(with: event, location: point, modifierFlags: [],
                        timestamp: ProcessInfo.processInfo.systemUptime, windowNumber: self.window.windowNumber,
                        context: nil, eventNumber: 1, clickCount: 1, pressure: 1)!
                    // Exercise WebKit's native responder even when the host keeps another app active.
                    if event == .leftMouseDown {
                        webView.mouseDown(with: click)
                    } else {
                        webView.mouseUp(with: click)
                    }
                }
            }
        }
    }

    func userContentController(_ userContentController: WKUserContentController,
                               didReceive message: WKScriptMessage,
                               replyHandler: @escaping (Any?, String?) -> Void) {
        replyHandler(nil, nil)
        guard let wire = message.body as? String,
            let parsed = try? JSONSerialization.jsonObject(with: Data(wire.utf8)) as? [String: Any],
            parsed["method"] as? String == "octoii.browser.cite",
            let args = parsed["args"] as? [String: Any] else { return }
        guard args["id"] as? String == "fixture",
            args["capability"] as? String == capability,
            args["name"] as? String == "Cite fixture element",
            let selector = args["selector"] as? String, selector.hasSuffix("button:nth-of-type(1)"),
            let rect = args["rect"] as? [String: Any], (rect["width"] as? Int ?? 0) > 0 else {
            fputs("Invalid Cite payload\n", stderr)
            exit(1)
        }
        print("Real WKWebView pointer selected the button and returned its exact Cite evidence")
        exit(0)
    }
}

let script = try String(contentsOfFile: CommandLine.arguments[1], encoding: .utf8)
let app = NSApplication.shared
app.setActivationPolicy(.accessory)
let probe = Probe()
probe.start(script: script)
DispatchQueue.main.asyncAfter(deadline: .now() + 8) {
    fputs("Timed out waiting for a trusted native pointer Cite\n", stderr)
    exit(1)
}
app.run()
