// Ghost in the bar: neutral at rest, breathing yellow while working, and urgent
// red when Ghost needs your attention in chat (a question, an unread reply, or
// an error).
// ghostd says how it stands in one small file in the session's runtime
// directory, whenever that changes and every half minute, and this watches
// the file: nothing here polls the daemon. A file gone old means the daemon is gone.
//
// Left click summons ghost-bar (opening directly to any unread reply, error,
// or open question). Hovering when Ghost is working (1+ parallel runs), has an
// open question, has open threads (unread or unexpired and not yet handed off),
// or has an update ready opens the compact popover. Right click opens settings.
import QtQuick
import Quickshell
import Quickshell.Io
import qs.Commons
import qs.Commons as Commons
import qs.Ui

BarWidget {
  id: root
  moduleName: "ferdousbhai.ghost"
  implicitWidth: button.implicitWidth
  implicitHeight: button.implicitHeight

  // ghostd says the same again every 30 seconds; a file this old, in
  // seconds, was left by one that was killed.
  readonly property int oldAfter: 120
  // Where the file is; a preview of the widget points it elsewhere.
  property string folder: Quickshell.env("XDG_RUNTIME_DIR") ? Quickshell.env("XDG_RUNTIME_DIR") + "/ghost" : ""
  // The file is only a file, and a question is the model's words: neither
  // is trusted to be short.
  readonly property int nameLength: 64
  readonly property int lineLength: 200
  readonly property int optionLength: 400
  readonly property int questionLength: 600
  readonly property int contextLength: 2400
  readonly property int maxStateBytes: 131072
  readonly property int maxJsonBytes: 1048576

  // What ghostd last said: { at, model: false | { where, runtime?, name, chosen },
  // modelOrder: [...], runtimes: [{ id, available, active, exhausted, signedOut, remainingPercent?, resetsAt?, tier? }],
  // decisionModel: false | { where, name, chosen },
  // running, runningCount, doing, question: null | { id, text, multiSelect, allowOther,
  // options: [{ value, label, description? }], questions: [...] }, unread, unreadCount, failed, restartNeeded }.
  property var said: ({})
  property bool fresh: false
  // Last parsed state.json payload excluding its heartbeat timestamp (`at`), so 30s heartbeats skip QML re-bindings.
  property string lastStateBody: ""
  // Accept providers (`local`, `agy`, `claude`, `codex`), specific sub accounts (`claude@summonghost`),
  // and opt-in API accounts (`api:anthropic`).
  readonly property var validRuntimes: ["local", "agy", "claude", "codex"]
  property var modelOrder: ["local", "agy", "claude", "codex"]
  property string modelOrderSig: "local,agy,claude,codex"
  readonly property bool customOrder: modelOrderSig !== "local,agy,claude,codex"
  property var runtimes: []
  property string runtimesSig: "[]"
  property var accounts: []
  property string accountsSig: "[]"

  function isValidOrderTarget(value) {
    var s = String(value || "")
    if (validRuntimes.indexOf(s) !== -1) return true
    if (/^(?:agy|claude|codex)@[a-z0-9][a-z0-9._-]{0,47}$/.test(s)) return true
    if (/^api:[a-z0-9][a-z0-9._-]{0,47}$/.test(s)) return true
    return false
  }

  function isObject(value) {
    return !!value && typeof value === "object" && !Array.isArray(value)
  }
  function clipped(value, length) {
    return typeof value === "string" ? value.slice(0, length) : ""
  }
  // Words a model or a command wrote, for the bar's tooltip, which may read its text as markup: with no
  // angle bracket there is no tag to read.
  function unmarked(text) {
    return String(text).replace(/</g, "\u2039").replace(/>/g, "\u203a")
  }
  readonly property bool running: fresh && said.running === true
  readonly property int runningCount: fresh ? Math.max(0, Math.min(99, Math.floor(Number(said.runningCount) || (running ? 1 : 0)))) : 0
  readonly property string doing: fresh ? clipped(said.doing, lineLength) : ""
  readonly property bool unread: fresh && said.unread === true
  readonly property int unreadCount: fresh ? Math.max(0, Math.min(99, Math.floor(Number(said.unreadCount) || (unread ? 1 : 0)))) : 0
  readonly property int openLanesCount: fresh ? Math.max(0, Math.min(99, Math.floor(Number(said.openLanesCount) || (unread ? unreadCount : 0)))) : 0
  readonly property double lanesRev: fresh ? Math.max(0, Math.floor(Number(said.lanesRev) || 0)) : 0
  readonly property bool failed: fresh && said.failed === true
  // The ghostd binary on disk is newer than the running daemon.
  readonly property bool restartNeeded: fresh && said.restartNeeded === true
  readonly property var question: fresh && isObject(said.question) ? said.question : null
  readonly property string questionId: question ? clipped(question.id, 128) : ""
  readonly property string questionLane: fresh ? cleanLaneId(said.questionLane) : ""
  readonly property string questionText: question ? clipped(question.text, questionLength) : ""
  readonly property bool questionMultiSelect: question ? question.multiSelect === true : false
  readonly property int questionCount: question && Array.isArray(question.questions) ? question.questions.length : (questionText !== "" ? 1 : 0)
  // The answers offered: { value, label, description }.
  property var options: []
  property string optionsSig: "[]"
  // away: no daemon. asking: it waits on you. working: a turn runs.
  // failed: a turn ended in error. unread: it answered and you have not looked. idle: at rest.
  readonly property string state_: !fresh ? "away" : questionText !== "" ? "asking" : running ? "working" : failed ? "failed" : unread ? "unread" : "idle"
  // Full urgent-red glyph signals conversation attention (questions, unread replies, errors).
  readonly property bool conversationUrgent: fresh && (questionText !== "" || unread || failed)

  // Update array-valued derived properties only when their serialized values change so frequent
  // `doing` updates never force Card.qml Repeaters to destroy and recreate items unnecessarily.
  function syncDerived(parsed, isFresh) {
    var nextOrder = []
    var rawOrder = isFresh && Array.isArray(parsed.modelOrder) ? parsed.modelOrder : []
    for (var i = 0; i < rawOrder.length; i++) {
      var oid = String(rawOrder[i] || "")
      if (isValidOrderTarget(oid) && nextOrder.indexOf(oid) === -1) nextOrder.push(oid)
    }
    if (nextOrder.length === 0) nextOrder = ["local", "agy", "claude", "codex"]
    var nextOrderSig = nextOrder.join(",")
    if (nextOrderSig !== root.modelOrderSig) {
      root.modelOrderSig = nextOrderSig
      root.modelOrder = nextOrder
    }

    var nextRuntimes = []
    var rawRuntimes = isFresh && Array.isArray(parsed.runtimes) ? parsed.runtimes : []
    for (var r = 0; r < rawRuntimes.length; r++) {
      var entry = isObject(rawRuntimes[r]) ? rawRuntimes[r] : {}
      var rid = String(entry.id || "")
      if (validRuntimes.indexOf(rid) === -1) continue
      nextRuntimes.push({
        id: rid,
        available: entry.available === true,
        active: entry.active === true,
        exhausted: entry.exhausted === true,
        signedOut: entry.signedOut === true,
        hasQuota: typeof entry.remainingPercent === "number",
        remainingPercent: typeof entry.remainingPercent === "number" ? Math.max(0, Math.min(100, Math.round(entry.remainingPercent))) : -1,
        tier: clipped(entry.tier, 40)
      })
    }
    var nextRuntimesSig = JSON.stringify(nextRuntimes)
    if (nextRuntimesSig !== root.runtimesSig) {
      root.runtimesSig = nextRuntimesSig
      root.runtimes = nextRuntimes
    }

    var nextAccounts = []
    var rawAccounts = isFresh && Array.isArray(parsed.accounts) ? parsed.accounts : []
    for (var a = 0; a < rawAccounts.length; a++) {
      var ae = isObject(rawAccounts[a]) ? rawAccounts[a] : {}
      var target = String(ae.target || "")
      if (!/^[A-Za-z0-9@~][A-Za-z0-9._:@\/~-]{0,159}$/.test(target)) continue
      nextAccounts.push({
        target: target,
        id: clipped(ae.id, 48),
        provider: clipped(ae.provider, 32),
        label: clipped(ae.label || ae.id, 64),
        auth: clipped(ae.auth, 8),
        defaultModel: clipped(ae.defaultModel, 80),
        plan: clipped(ae.plan, 40),
        available: ae.available === true,
        active: ae.active === true,
        exhausted: ae.exhausted === true,
        signedOut: ae.signedOut === true,
        hasQuota: typeof ae.remainingPercent === "number",
        remainingPercent: typeof ae.remainingPercent === "number" ? Math.max(0, Math.min(100, Math.round(ae.remainingPercent))) : -1
      })
    }
    var nextAccountsSig = JSON.stringify(nextAccounts)
    if (nextAccountsSig !== root.accountsSig) {
      root.accountsSig = nextAccountsSig
      root.accounts = nextAccounts
    }

    var nextOptions = []
    var q = isFresh && isObject(parsed.question) ? parsed.question : null
    var offered = q && Array.isArray(q.options) ? q.options : []
    for (var o = 0; o < offered.length; o++) {
      var label = offered[o] ? clipped(offered[o].label, optionLength) : ""
      var value = offered[o] && typeof offered[o].value === "string" && offered[o].value !== "" ? clipped(offered[o].value, optionLength) : label
      if (label !== "") nextOptions.push({ value: value, label: label, description: clipped(offered[o].description, optionLength) })
    }
    var nextOptionsSig = JSON.stringify(nextOptions)
    if (nextOptionsSig !== root.optionsSig) {
      root.optionsSig = nextOptionsSig
      root.options = nextOptions
    }
  }

  function read(text) {
    var raw = String(text || "")
    if (raw.length > root.maxStateBytes) raw = ""
    var atMatch = /(?:^|[{,\s])"at"\s*:\s*(\d+)/.exec(raw)
    var at = atMatch ? Number(atMatch[1]) : 0
    var left = at > 0 ? Math.min(root.oldAfter, at + root.oldAfter - Date.now() / 1000) : 0
    var nextFresh = left > 0
    var body = atMatch ? raw.replace(/(^|[{,\s])"at"\s*:\s*\d+/, "$1\"at\":0") : raw
    if (!(nextFresh && root.fresh && body === root.lastStateBody)) {
      var parsed
      try { parsed = raw !== "" ? JSON.parse(raw) : {} } catch (e) { parsed = {} }
      if (!root.isObject(parsed)) parsed = {}
      var parsedAt = Number(parsed.at)
      if (parsedAt !== at) {
        left = parsedAt > 0 ? Math.min(root.oldAfter, parsedAt + root.oldAfter - Date.now() / 1000) : 0
        nextFresh = left > 0
      }
      root.lastStateBody = body
      root.said = parsed
      root.fresh = nextFresh
      root.syncDerived(parsed, nextFresh)
      if (!nextFresh) {
        root.lastStatusAtMs = 0
      }
    }
    // Nothing tells of a daemon that was killed, so the file's own age has
    // to: one timer, set for the moment it goes old, which a living
    // daemon's next word sets again long before it runs out.
    if (nextFresh) {
      old.interval = Math.max(1000, Math.ceil(left * 1000))
      old.restart()
    } else {
      old.stop()
    }
  }
  FileView {
    id: view
    path: root.folder !== "" ? root.folder + "/state.json" : ""
    watchChanges: root.folder !== ""
    printErrors: false
    onLoaded: root.read(view.text())
    onLoadFailed: root.read("")
    onFileChanged: reload()
  }
  // Runs out only when no word came in time. It reads the file once more
  // before believing that, should the watch itself have been lost.
  Timer {
    id: old
    onTriggered: view.reload()
  }
  // A watch tells of the file arriving only in a folder that is there as
  // the watch is set, and ghostd may start after the bar: so the folder is
  // made here first, once, and the file read again.
  Process {
    running: root.folder !== ""
    command: ["mkdir", "-p", "-m", "700", "--", root.folder]
    onExited: view.reload()
  }

  // The widget's words, in the language picked in Omarchy and followed as
  // it changes (i18n/en.json and its translations).
  Commons.Translations { id: strings; directory: Qt.resolvedUrl("i18n") }

  // How it stands, in the widget's own words: nothing a file wrote reaches
  // the bar's tooltip, which may read its text as markup.
  readonly property string standing: strings.t("state." + state_)
  // The name of what answers, as ghostd knows it; "" where it has none.
  readonly property string answering: {
    if (!fresh || !isObject(said.model)) return ""
    var base = clipped(said.model.name, nameLength)
    if (base === "") return ""
    var auth = clipped(said.model.auth, 8)
    var acctId = clipped(said.model.account, 48)
    var acctLabel = acctId
    if (acctId !== "") {
      for (var i = 0; i < accounts.length; i++) {
        if (accounts[i].id === acctId && (auth === "" || accounts[i].auth === auth) && accounts[i].label !== "") {
          acctLabel = accounts[i].label
          break
        }
      }
    }
    if (auth === "api") return clipped(base + " · API", nameLength)
    if (acctId !== "" && acctId !== "main") return clipped(base + " · " + acctLabel, nameLength)
    return base
  }
  readonly property string decisionAnswering: fresh && isObject(said.decisionModel) ? clipped(said.decisionModel.name, nameLength) : ""
  readonly property string decisionWhere: fresh && isObject(said.decisionModel) ? clipped(said.decisionModel.where, 16) : ""
  readonly property bool decisionIsLocal: decisionWhere === "local"
  readonly property string decisionChosen: fresh && isObject(said.decisionModel) ? clipped(said.decisionModel.chosen, 200) : ""
  // What answers, in a line.
  readonly property string answers: {
    if (!fresh) return ""
    var model = said.model
    if (!isObject(model)) return strings.t("model.none")
    var named = clipped(model.name, nameLength) !== "" ? clipped(model.name, nameLength) : strings.t("model.unnamed")
    return strings.t(model.where === "cloud" ? "model.cloud" : "model.local").arg(named)
  }

  // The card, open or not; the shell closes it by close() on a click
  // anywhere else. `hoverPreview` shows the compact popover (working parallel
  // runs, open questions, open/unhanded-off threads, and update notice).
  property bool popupOpen: false
  property bool hoverPreview: false
  readonly property bool hasHoverContent: fresh && (running || questionText !== "" || unread || failed || openLanesCount > 0 || restartNeeded)
  function close() {
    hoverOpenTimer.stop()
    hoverCloseTimer.stop()
    popupOpen = false
    hoverPreview = false
  }
  // Live parallel runs (`workingLanes`), open/waiting threads (`openLanes`), and in-flight question context,
  // loaded on demand from lightweight `ghost status --conversation --json` (skipping `/api/remote` tailscale
  // probes; full `ghost status --json` runs only when opening the clicked settings card).
  property var workingLanes: []
  property var openLanes: []
  property string questionTitle: ""
  property string questionSaid: ""
  property var questionDrafts: []
  property bool convPending: false
  property double lastConvStatusAtMs: 0
  property bool reachPending: false
  property double lastStatusAtMs: 0
  function refreshConversation(force) {
    if (!fresh) return
    if (convStatus.running) {
      if (force) convPending = true
      return
    }
    if (!force && lastConvStatusAtMs > 0 && (Date.now() - lastConvStatusAtMs) < 1000) return
    convPending = false
    convStatus.running = true
  }
  function refreshStatus(force) {
    if (!fresh) return
    if (reaching.running) {
      if (force) reachPending = true
      return
    }
    if (!force && lastStatusAtMs > 0 && (Date.now() - lastStatusAtMs) < 1000) return
    reachPending = false
    reaching.running = true
  }
  onQuestionIdChanged: {
    questionTitle = ""
    questionSaid = ""
    questionDrafts = []
    if (questionId !== "" && popupOpen && hoverPreview) refreshConversation(true)
  }
  onRunningChanged: {
    if (!running) workingLanes = []
    if (popupOpen && hoverPreview) refreshConversation(true)
  }
  onRunningCountChanged: {
    if (popupOpen && hoverPreview) refreshConversation(true)
  }
  onDoingChanged: {
    if (popupOpen && hoverPreview && running) refreshConversation(false)
  }
  onUnreadChanged: {
    if (popupOpen && hoverPreview) refreshConversation(true)
  }
  onOpenLanesCountChanged: {
    if (openLanesCount === 0 && !unread && !failed) openLanes = []
    else if (popupOpen && hoverPreview) refreshConversation(true)
  }
  onLanesRevChanged: {
    if (popupOpen && hoverPreview) refreshConversation(true)
  }
  onFailedChanged: {
    if (popupOpen && hoverPreview) refreshConversation(true)
  }
  // While the hover preview is open and turns are actively running, refresh live `doing` text across parallel runs.
  Timer {
    id: liveWorkTimer
    interval: 1500
    repeat: true
    running: root.popupOpen && root.hoverPreview && root.running && root.fresh
    onTriggered: root.refreshConversation(true)
  }
  // Whether a phone can reach the ghost is asked of it when the full card
  // opens (hover only queries lightweight `--conversation`), never on an idle background timer.
  property var reach: null
  onPopupOpenChanged: {
    if (popupOpen && fresh) {
      if (hoverPreview) {
        if (running || unread || failed || openLanesCount > 0 || questionText !== "") refreshConversation(false)
      } else {
        if (!reaching.running && (lastStatusAtMs === 0 || (Date.now() - lastStatusAtMs) >= 1000)) reach = null
        refreshStatus(false)
      }
    } else if (!popupOpen) {
      hoverOpenTimer.stop()
      hoverCloseTimer.stop()
      hoverPreview = false
    }
  }
  onHoverPreviewChanged: {
    if (popupOpen && !hoverPreview && fresh) {
      if (!reaching.running && (lastStatusAtMs === 0 || (Date.now() - lastStatusAtMs) >= 1000)) reach = null
      refreshStatus(false)
    }
  }
  Timer {
    id: hoverOpenTimer
    interval: 180
    onTriggered: {
      if (!root.hasHoverContent || !button.tooltipHovered || root.popupOpen) return
      if (root.bar && root.bar.activePopout && root.bar.activePopout !== root) return
      if (root.bar) root.bar.hideTooltip(button)
      root.hoverPreview = true
      root.popupOpen = true
    }
  }
  Timer {
    id: hoverCloseTimer
    interval: 280
    onTriggered: {
      if (root.popupOpen && root.hoverPreview && !button.tooltipHovered && !popup.containsMouse) {
        root.close()
      }
    }
  }
  function updateHoverState() {
    if (button.tooltipHovered) {
      hoverCloseTimer.stop()
      if (!root.popupOpen && root.hasHoverContent) {
        if (root.bar && root.bar.activePopout && root.bar.activePopout !== root) return
        if (root.running || root.unread || root.failed || root.openLanesCount > 0 || root.questionText !== "") root.refreshConversation(false)
        hoverOpenTimer.restart()
      }
    } else {
      hoverOpenTimer.stop()
      if (root.popupOpen && root.hoverPreview && !popup.containsMouse) {
        hoverCloseTimer.restart()
      }
    }
  }
  Connections {
    target: button
    function onTooltipHoveredChanged() { root.updateHoverState() }
  }
  Connections {
    target: popup
    function onContainsMouseChanged() {
      if (popup.containsMouse) hoverCloseTimer.stop()
      else if (root.popupOpen && root.hoverPreview && !button.tooltipHovered) hoverCloseTimer.restart()
    }
  }
  function loadModels() {
    if (fresh) listing.running = true
  }
  function loadDecisionModels() {
    if (fresh) listingDecisions.running = true
  }

  // The models across installed runtimes (`ghost model list --json`) when the picker opens:
  // each `{ id, name, cloud, runtime }`. A model id is validated strictly before it can become an argument to `ghost model`.
  property var models: []
  // The pinned model choice ("local", "agy", "claude", "codex", or a model id); "" for automatic default.
  readonly property string chosen: fresh && isObject(said.model) ? clipped(said.model.chosen, 200) : ""
  Process {
    id: listing
    command: ["ghost", "model", "list", "--json"]
    stdout: StdioCollector {
      onStreamFinished: {
        var kept = []
        try {
          var raw = String(text || "")
          if (raw.length > root.maxJsonBytes) throw new Error("too large")
          var parsed = JSON.parse(raw)
          var listed = root.isObject(parsed) ? parsed.models : null
          for (var i = 0; Array.isArray(listed) && i < listed.length; i++) {
            var item = root.isObject(listed[i]) ? listed[i] : null
            if (!item) continue
            var id = String(item.id || "")
            var name = root.clipped(item.name || id, 120)
            var cloud = item.where === "cloud"
            var rt = root.clipped(item.runtime || "", 16)
            if (/^[A-Za-z0-9@~][A-Za-z0-9._:@\/~-]{0,159}$/.test(id)) kept.push({ id: id, name: name, cloud: cloud, runtime: rt })
          }
        } catch (e) { kept = [] }
        root.models = kept
      }
    }
  }
  // Available decision models (reachable local llama.cpp models + configured cloud classifiers), asked through
  // `ghost decide model list --json` when the decision-model picker opens.
  property var decisionModels: []
  readonly property var decisionProviders: {
    var seen = []
    for (var i = 0; i < decisionModels.length; i++) if (seen.indexOf(decisionModels[i].provider) === -1) seen.push(decisionModels[i].provider)
    return seen
  }
  property string decisionProvider: ""
  readonly property string decisionShowing: decisionProvider !== "" && decisionProviders.indexOf(decisionProvider) !== -1 ? decisionProvider
    : decisionChosen.indexOf("/") > 0 && decisionProviders.indexOf(decisionChosen.slice(0, decisionChosen.indexOf("/"))) !== -1 ? decisionChosen.slice(0, decisionChosen.indexOf("/"))
    : decisionProviders.length > 0 ? decisionProviders[0] : ""
  function decisionModelsOf(name) {
    var out = []
    for (var i = 0; i < decisionModels.length; i++) if (decisionModels[i].provider === name) out.push(decisionModels[i].model)
    if (decisionChosen.indexOf(name + "/") === 0) {
      var used = decisionChosen.slice(name.length + 1), at = out.indexOf(used)
      if (at > 0) out.splice(at, 1)
      if (at !== 0) out.unshift(used)
    }
    return out
  }
  Process {
    id: listingDecisions
    command: ["ghost", "decide", "model", "list", "--json"]
    stdout: StdioCollector {
      onStreamFinished: {
        var kept = []
        try {
          var raw = String(text || "")
          if (raw.length > root.maxJsonBytes) throw new Error("too large")
          var parsed = JSON.parse(raw)
          var listed = root.isObject(parsed) ? parsed.latest : null
          for (var i = 0; Array.isArray(listed) && i < listed.length; i++) {
            var item = root.isObject(listed[i]) ? listed[i] : null
            if (!item) continue
            var provider = String(item.provider || ""), model = String(item.model || "")
            if (/^[A-Za-z0-9][A-Za-z0-9._:@-]{0,63}$/.test(provider) && /^[A-Za-z0-9@~][A-Za-z0-9._:@\/~-]{0,119}$/.test(model)) kept.push({ provider: provider, model: model })
          }
        } catch (e) { kept = [] }
        root.decisionModels = kept
      }
    }
  }
  Process { id: launchingBar }
  function cleanLaneId(id) {
    var clean = String(id || "").trim()
    return /^[A-Za-z0-9_-]{1,32}$/.test(clean) ? clean : ""
  }
  function openLane(laneId) {
    var clean = cleanLaneId(laneId)
    if (clean === "") return
    close()
    launchingBar.running = false
    launchingBar.command = ["ghost-bar", "--lane", clean]
    launchingBar.running = true
  }
  function openQuestionLane() {
    if (questionLane !== "") openLane(questionLane)
    else summon()
  }
  function newChat() {
    close()
    launchingBar.running = false
    launchingBar.command = ["ghost-bar", "--new"]
    launchingBar.running = true
  }
  Process { id: choosing }
  function choose(id) {
    var cleanId = String(id)
    if (!/^[A-Za-z0-9@~][A-Za-z0-9._:@\/~-]{0,159}$/.test(cleanId)) return
    choosing.running = false
    choosing.command = ["ghost", "model", "-q", "--", cleanId]
    choosing.running = true
  }
  function chooseDefault() {
    choosing.running = false
    choosing.command = ["ghost", "model", "-q", "default"]
    choosing.running = true
  }
  function chooseLocal() {
    choosing.running = false
    choosing.command = ["ghost", "model", "-q", "local"]
    choosing.running = true
  }
  function chooseAgy() {
    choosing.running = false
    choosing.command = ["ghost", "model", "-q", "agy"]
    choosing.running = true
  }
  function chooseClaude() {
    choosing.running = false
    choosing.command = ["ghost", "model", "-q", "claude"]
    choosing.running = true
  }
  function chooseCodex() {
    choosing.running = false
    choosing.command = ["ghost", "model", "-q", "codex"]
    choosing.running = true
  }
  // Signing in is Omarchy's (`omarchy agent account add`): it installs a missing CLI and runs the provider's own
  // login in a terminal of its own, so the card closes and the terminal has the keyboard.
  readonly property var signInRuntimes: ["agy", "claude", "codex"]
  Process { id: signingIn }
  function signIn(runtimeId) {
    var id = String(runtimeId || "")
    if (signInRuntimes.indexOf(id) === -1) return
    close()
    signingIn.running = false
    signingIn.command = ["omarchy-launch-floating-terminal-with-presentation", "omarchy agent account add " + id]
    signingIn.running = true
  }
  function runSetup() {
    close()
    signingIn.running = false
    signingIn.command = ["omarchy-launch-floating-terminal-with-presentation", "ghost setup"]
    signingIn.running = true
  }
  function setupLocal() {
    close()
    signingIn.running = false
    signingIn.command = ["omarchy-launch-floating-terminal-with-presentation", "ghost setup --local"]
    signingIn.running = true
  }
  function setupDecisionLocal() {
    close()
    signingIn.running = false
    signingIn.command = ["omarchy-launch-floating-terminal-with-presentation", "ghost setup --decision local"]
    signingIn.running = true
  }
  function addApiAccount() {
    close()
    signingIn.running = false
    signingIn.command = ["omarchy-launch-floating-terminal-with-presentation", "ghost account add --api"]
    signingIn.running = true
  }
  Process { id: ordering }
  function moveRuntime(runtimeId, delta) {
    var order = modelOrder.slice()
    var index = order.indexOf(String(runtimeId || ""))
    var target = index + delta
    if (index < 0 || index >= order.length || target < 0 || target >= order.length) return
    var tmp = order[index]
    order[index] = order[target]
    order[target] = tmp
    for (var i = 0; i < order.length; i++) {
      if (!isValidOrderTarget(order[i])) return
    }
    ordering.running = false
    ordering.command = ["ghost", "model", "order", "-q"].concat(order)
    ordering.running = true
  }
  function resetModelOrder() {
    ordering.running = false
    ordering.command = ["ghost", "model", "order", "-q", "default"]
    ordering.running = true
  }
  Process { id: choosingDecision }
  function chooseDecision(provider, model) {
    var cleanProvider = String(provider), cleanModel = String(model)
    if (!/^[A-Za-z0-9][A-Za-z0-9._:@-]{0,63}$/.test(cleanProvider) || !/^[A-Za-z0-9@~][A-Za-z0-9._:@\/~-]{0,119}$/.test(cleanModel)) return
    choosingDecision.running = false
    choosingDecision.command = ["ghost", "decide", "model", "-q", "--", cleanProvider + "/" + cleanModel]
    choosingDecision.running = true
  }
  function chooseDecisionLocal() {
    choosingDecision.running = false
    choosingDecision.command = ["ghost", "decide", "model", "-q", "local"]
    choosingDecision.running = true
  }
  // Turn raw markdown prose into compact, readable plain text focused on the active decision (never the stale head of a long turn).
  function formatQuestionContext(raw) {
    var text = String(raw || "").replace(/\r\n/g, "\n").trim()
    if (text === "") return ""
    // In multi-decision reviews (e.g. Overview + --- + Decision 1/8), prefer the trailing section after the last horizontal rule.
    var parts = text.split(/\n[ \t]*-{3,}[ \t]*\n/)
    if (parts.length > 1) {
      var tailSection = parts[parts.length - 1].trim()
      if (tailSection.length >= 60) text = tailSection
    }
    text = text.replace(/\[([^\]\n]+)\]\((?:file:\/\/|https?:\/\/)[^)\s]+\)/g, "$1")
    text = text.replace(/^#{1,6}\s+/gm, "")
    text = text.replace(/^([ \t]*)>\s?/gm, "$1")
    text = text.replace(/\*\*([^*\n]+)\*\*/g, "$1")
    text = text.replace(/`([^`\n]+)`/g, "$1")
    text = text.replace(/\n{3,}/g, "\n\n").trim()
    if (text.length <= root.contextLength) return text
    var tail = text.slice(text.length - root.contextLength)
    var nl = tail.indexOf("\n")
    if (nl > 0 && nl < 240) tail = tail.slice(nl + 1).trimStart()
    return "\u2026" + tail
  }
  function formatAge(secs) {
    var s = Math.max(0, Math.floor(Number(secs) || 0))
    if (s < 60) return "now"
    if (s < 3600) return Math.floor(s / 60) + "m"
    if (s < 86400) return Math.floor(s / 3600) + "h"
    if (s < 604800) return Math.floor(s / 86400) + "d"
    return Math.floor(s / 604800) + "w"
  }
  function parseLanes(status) {
    var conv = root.isObject(status) && root.isObject(status.conversation) ? status.conversation : {}
    var active = Array.isArray(conv.activeLanes) ? conv.activeLanes : []
    var activeSet = Object.create(null)
    var working = []
    var open = []
    var titleForQuestion = ""
    var saidForQuestion = ""
    var draftsForQuestion = []
    for (var i = 0; i < active.length; i++) {
      var a = root.isObject(active[i]) ? active[i] : {}
      var lid = root.cleanLaneId(a.lane)
      if (lid === "") continue
      activeSet[lid] = true
      var qObj = root.isObject(a.question) ? a.question : null
      var qid = qObj ? root.clipped(qObj.id, 128) : ""
      var isForegroundQuestion = qid !== "" && qid === root.questionId
      if (isForegroundQuestion) {
        titleForQuestion = root.clipped(a.asked || "", 80)
        saidForQuestion = root.formatQuestionContext(typeof a.questionSaid === "string" ? a.questionSaid : (a.said || ""))
        var rawDrafts = Array.isArray(a.drafts) ? a.drafts : (root.isObject(a.draft) ? [a.draft] : [])
        for (var k = 0; k < rawDrafts.length; k++) {
          var d = root.isObject(rawDrafts[k]) ? rawDrafts[k] : null
          if (!d) continue
          var dApp = String(d.app || "").trim()
          var dId = String(d.id || "").trim()
          var dText = root.clipped(d.text || "", root.contextLength)
          if (["wacli", "tgcli", "sigcli", "cloudmail", "icloud"].indexOf(dApp) >= 0 && dId !== "" && dId.length <= 1000 && !dId.startsWith("-") && !/[\x00-\x1f\x7f]/.test(dId) && dText !== "") {
            draftsForQuestion.push({ app: dApp, id: dId, title: root.clipped(d.title || dApp, 80), text: dText })
          }
        }
        // Keep a lone foreground question inline only; if other parallel runs are active, show them in Working.
        continue
      }
      if (qObj) {
        open.push({
          lane: lid,
          title: root.clipped(a.asked || lid, 80),
          preview: root.clipped(qObj.text || strings.t("state.asking"), 120),
          unread: true,
          failed: false,
          asking: true,
          ageText: ""
        })
        continue
      }
      var followCount = Array.isArray(a.followUp) ? a.followUp.length : 0
      working.push({
        lane: lid,
        asked: root.clipped(a.asked || lid, 80),
        doing: root.clipped(a.doing || "", 120),
        queued: followCount
      })
    }
    var rawOpen = Array.isArray(conv.openLanes) ? conv.openLanes : (Array.isArray(conv.unreadLanes) ? conv.unreadLanes : [])
    var seenOpen = Object.create(null)
    for (var j = 0; j < rawOpen.length; j++) {
      var u = root.isObject(rawOpen[j]) ? rawOpen[j] : {}
      var ulid = root.cleanLaneId(u.lane)
      if (ulid === "" || activeSet[ulid] || seenOpen[ulid]) continue
      seenOpen[ulid] = true
      var isUnread = u.unread === undefined ? true : (u.unread === true)
      open.push({
        lane: ulid,
        title: root.clipped(u.title || ulid, 80),
        preview: root.clipped(u.preview || "", 120),
        unread: isUnread,
        failed: u.failed === true,
        asking: false,
        ageText: typeof u.ageSecs === "number" ? root.formatAge(u.ageSecs) : ""
      })
    }
    root.questionTitle = titleForQuestion
    root.questionSaid = saidForQuestion
    root.questionDrafts = draftsForQuestion
    root.workingLanes = working
    root.openLanes = open
  }
  Process {
    id: convStatus
    command: ["ghost", "status", "--conversation", "--json"]
    onExited: {
      if (root.convPending && root.fresh) {
        root.convPending = false
        convStatus.running = true
      }
    }
    stdout: StdioCollector {
      onStreamFinished: {
        root.lastConvStatusAtMs = Date.now()
        try {
          var raw = String(text || "")
          if (raw.length > root.maxJsonBytes) throw new Error("too large")
          root.parseLanes(JSON.parse(raw))
        } catch (e) {
          root.questionTitle = ""
          root.questionSaid = ""
          root.questionDrafts = []
          root.workingLanes = []
          root.openLanes = []
        }
      }
    }
  }
  Process {
    id: reaching
    command: ["ghost", "status", "--json"]
    onExited: {
      if (root.reachPending && root.fresh) {
        root.reachPending = false
        reaching.running = true
      }
    }
    stdout: StdioCollector {
      onStreamFinished: {
        root.lastStatusAtMs = Date.now()
        root.lastConvStatusAtMs = root.lastStatusAtMs
        try {
          var raw = String(text || "")
          if (raw.length > root.maxJsonBytes) throw new Error("too large")
          var status = JSON.parse(raw)
          var remote = root.isObject(status) && root.isObject(status.remote) ? status.remote : {}
          var app = root.isObject(remote.app) ? remote.app : {}
          root.reach = {
            on: remote.state === "on",
            host: root.clipped(remote.hostname, 253),
            link: /^https:\/\//.test(String(app.url || "")) ? root.clipped(app.url, 400) : ""
          }
          root.parseLanes(status)
        } catch (e) {
          root.reach = { on: false, host: "", link: "" }
          root.questionTitle = ""
          root.questionSaid = ""
          root.questionDrafts = []
          root.workingLanes = []
          root.openLanes = []
        }
      }
    }
  }

  // What the card's buttons run. Nothing the model or a file wrote is ever
  // part of a shell's line: each is its own argument, handed over whole.
  function summon() {
    close()
    if (root.bar) root.bar.run("ghost-bar")
  }
  Process { id: answerProc }
  function cleanAnswerArg(raw) {
    var value = String(raw || "").trim()
    return value !== "" && value.length <= root.optionLength && !/[\x00-\x1f\x7f]/.test(value) ? value : ""
  }
  function answer(value) {
    var cleanVal = cleanAnswerArg(value)
    if (cleanVal === "" || answerProc.running) return
    var cleanId = cleanAnswerArg(root.questionId)
    close()
    answerProc.command = cleanId !== "" && !cleanId.startsWith("-")
      ? ["ghost", "answer", "-q", "--id", cleanId, "--", cleanVal]
      : ["ghost", "answer", "-q", "--", cleanVal]
    answerProc.running = true
  }
  function answerMulti(values) {
    if (!Array.isArray(values) || answerProc.running) return
    var cmd = ["ghost", "answer", "-q"]
    var cleanId = cleanAnswerArg(root.questionId)
    if (cleanId !== "" && !cleanId.startsWith("-")) cmd.push("--id", cleanId)
    var count = 0
    for (var i = 0; i < values.length; i++) {
      var cleanVal = cleanAnswerArg(values[i])
      if (cleanVal !== "") {
        cmd.push("--pick=" + cleanVal)
        count++
      }
    }
    if (count === 0) return
    close()
    answerProc.command = cmd
    answerProc.running = true
  }
  Process { id: openingDraft }
  function openDraft(app, id) {
    if (openingDraft.running) return
    var dApp = String(app || "").trim()
    var dId = String(id || "").trim()
    if (["wacli", "tgcli", "sigcli", "cloudmail", "icloud"].indexOf(dApp) < 0 || dId === "" || dId.length > 1000 || dId.startsWith("-") || /[\x00-\x1f\x7f]/.test(dId)) return
    close()
    openingDraft.command = [dApp, "open", dId]
    openingDraft.running = true
  }
  Process { id: stopping }
  function stop() {
    stopping.running = false
    stopping.command = ["ghost", "stop", "-q"]
    stopping.running = true
  }
  function stopAll() {
    stopping.running = false
    stopping.command = ["ghost", "stop", "-q", "--all"]
    stopping.running = true
  }
  function stopLane(laneId) {
    var clean = cleanLaneId(laneId)
    if (clean === "") return
    stopping.running = false
    stopping.command = ["ghost", "stop", "-q", "--lane", clean]
    stopping.running = true
  }
  property var pendingCloses: []
  Process {
    id: laneAction
    onExited: {
      if (root.pendingCloses.length > 0) {
        var next = root.pendingCloses[0]
        root.pendingCloses = root.pendingCloses.slice(1)
        laneAction.command = ["ghost", "lane", "close", "-q", "--", next]
        laneAction.running = true
      } else if (root.popupOpen && root.fresh) {
        root.refreshConversation(true)
      }
    }
  }
  function closeLane(laneId) {
    var clean = cleanLaneId(laneId)
    if (clean === "") return
    var kept = []
    for (var i = 0; i < openLanes.length; i++) if (openLanes[i].lane !== clean) kept.push(openLanes[i])
    openLanes = kept
    if (laneAction.running) {
      if (pendingCloses.indexOf(clean) === -1) pendingCloses = pendingCloses.concat([clean])
      return
    }
    laneAction.command = ["ghost", "lane", "close", "-q", "--", clean]
    laneAction.running = true
  }
  Process { id: restarting; command: ["systemctl", "--user", "restart", "ghostd.service"] }
  function restart() {
    close()
    restarting.running = true
  }
  Process { id: copying }
  function copyLink() {
    if (!reach || reach.link === "") return
    copying.running = false
    copying.command = ["wl-copy", "--", reach.link]
    copying.running = true
  }

  // How strongly the working ghost is drawn, 1 at rest. It moves only while a turn runs, and not at all when the
  // owner has turned animations off (`Style.duration` is then 0).
  property real breath: 1
  readonly property bool breathing: state_ === "working" && Style.duration(1) > 0
  onBreathingChanged: if (!breathing) breath = 1
  SequentialAnimation on breath {
    running: root.breathing
    loops: Animation.Infinite
    NumberAnimation { to: 0.35; duration: 900; easing.type: Easing.InOutSine }
    NumberAnimation { to: 1; duration: 900; easing.type: Easing.InOutSine }
  }

  WidgetButton {
    id: button
    anchors.fill: parent
    bar: root.bar
    // The ghost; in outline while it works; struck through when there is none.
    text: root.state_ === "away" ? "󰧵" : root.state_ === "working" ? "󱙝" : "󰊠"
    // Breathing yellow while working, full urgent red for conversation attention (asking, unread, error).
    active: root.state_ === "working" || root.conversationUrgent
    activeColor: root.state_ === "working"
      ? Qt.rgba(Commons.Color.warning.r, Commons.Color.warning.g, Commons.Color.warning.b, root.breath)
      : (root.bar ? root.bar.urgent : Commons.Color.urgent)
    dimmed: root.state_ === "away"
    tooltipText: root.hasHoverContent || root.popupOpen ? ""
      : root.state_ === "working" && root.doing !== ""
        ? (root.runningCount > 1 ? root.runningCount + " · " + root.unmarked(root.doing) : root.unmarked(root.doing))
        : root.state_ === "idle" ? strings.t("tooltip.rest") : strings.t("tooltip.hint").arg(root.standing)
    onPressed: function(mouseButton) {
      hoverOpenTimer.stop()
      hoverCloseTimer.stop()
      if (mouseButton === Qt.RightButton) {
        if (root.popupOpen && root.hoverPreview) {
          root.hoverPreview = false
        } else {
          root.hoverPreview = false
          root.popupOpen = !root.popupOpen
        }
      } else if (mouseButton === Qt.LeftButton) {
        root.summon()
      }
    }
  }

  // The card's content, for whoever looks at it without the popup around it.
  property alias panel: card

  PopupCard {
    id: popup
    anchorItem: root
    bar: root.bar
    owner: root
    open: root.popupOpen
    triggerMode: root.hoverPreview ? "hover" : "click"
    contentWidth: popup.fittedContentWidth(Style.space(400))
    contentHeight: popup.fittedContentHeight(card.implicitHeight)

    // On a screen too short for everything, the card scrolls.
    Flickable {
      anchors.fill: parent
      contentWidth: width
      contentHeight: card.implicitHeight
      clip: true
      boundsBehavior: Flickable.StopAtBounds
      flickableDirection: Flickable.VerticalFlick
      interactive: contentHeight > height

      Card {
        id: card
        width: parent.width
        widget: root
        words: strings
      }
    }
  }
}
