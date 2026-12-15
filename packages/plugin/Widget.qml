// Ghost in the bar: neutral at rest, breathing yellow while working, urgent
// red when Ghost needs your attention in chat (a question, an unread reply, or
// an error), and a corner red dot on neutral foreground when curated For you
// items wait while chat is calm.
// ghostd says how it stands in one small file in the session's runtime
// directory, whenever that changes and every half minute, and this watches
// the file: nothing here polls the daemon. A file gone old means the daemon is gone.
//
// Left click on urgent red / idle / working summons ghost-bar (opening directly
// to any unread reply, error, or open question). Left click on neutral + red dot
// For you toggles the pinned For you popover (with a Chat button to summon ghost-bar).
// Hovering when replies, For you items, a question, or an update wait opens the
// compact popover. Right click opens the Ghost settings card (Card.qml).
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
  readonly property int optionsShown: 8

  // What ghostd last said: { at, inbox, forYou, model: false | { where, runtime?, name, chosen },
  // modelOrder: [...], runtimes: [{ id, available, active, exhausted, remainingPercent?, resetsAt?, tier? }],
  // decisionModel: false | { where, name, chosen },
  // running, runningCount, doing, question: null | { id, text, multiSelect, allowOther,
  // options: [{ value, label, description? }], questions: [...] }, unread, unreadCount, failed, restartNeeded }.
  property var said: ({})
  property bool fresh: false
  // Last parsed state.json payload excluding its heartbeat timestamp (`at`), so 30s heartbeats skip QML re-bindings.
  property string lastStateBody: ""
  readonly property var validRuntimes: ["local", "agy", "claude", "codex"]
  property var modelOrder: ["local", "agy", "claude", "codex"]
  property string modelOrderSig: "local,agy,claude,codex"
  readonly property bool customOrder: modelOrderSig !== "local,agy,claude,codex"
  property var runtimes: []
  property string runtimesSig: "[]"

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
  readonly property bool failed: fresh && said.failed === true
  // How many things arrived and wait for the owner's next message to the ghost.
  readonly property int waiting: fresh ? Math.max(0, Math.min(999, Math.floor(Number(said.inbox) || 0))) : 0
  // How many curated items are in For you (`ghost for-you`).
  readonly property int forYouCount: fresh ? Math.max(0, Math.min(999, Math.floor(Number(said.forYou) || 0))) : 0
  // The ghostd binary on disk is newer than the running daemon.
  readonly property bool restartNeeded: fresh && said.restartNeeded === true
  readonly property var question: fresh && said.question && typeof said.question === "object" ? said.question : null
  readonly property string questionId: question ? clipped(question.id, 128) : ""
  readonly property string questionText: question ? clipped(question.text, questionLength) : ""
  readonly property bool questionMultiSelect: question ? question.multiSelect === true : false
  readonly property int questionCount: question && Array.isArray(question.questions) ? question.questions.length : (questionText !== "" ? 1 : 0)
  // The answers offered: { value, label, description }.
  property var options: []
  property string optionsSig: "[]"
  // away: no daemon. asking: it waits on you. working: a turn runs.
  // failed: a turn ended in error. unread: it answered and you have not looked. idle: at rest.
  readonly property string state_: !fresh ? "away" : questionText !== "" ? "asking" : running ? "working" : failed ? "failed" : unread ? "unread" : "idle"
  // Full urgent-red glyph is reserved for conversation attention (questions, unread replies, errors);
  // curated For you items show a corner red dot next to the neutral glyph while chat is idle.
  readonly property bool conversationUrgent: fresh && (questionText !== "" || unread || failed)
  readonly property bool forYouWaiting: fresh && !running && !conversationUrgent && forYouCount > 0

  // Update array-valued derived properties only when their serialized values change so frequent
  // `doing` updates never force Card.qml Repeaters to destroy and recreate items unnecessarily.
  function syncDerived(parsed, isFresh) {
    var nextOrder = []
    var rawOrder = isFresh && Array.isArray(parsed.modelOrder) ? parsed.modelOrder : []
    for (var i = 0; i < rawOrder.length; i++) {
      var oid = String(rawOrder[i] || "")
      if (validRuntimes.indexOf(oid) !== -1 && nextOrder.indexOf(oid) === -1) nextOrder.push(oid)
    }
    if (nextOrder.length === 0) nextOrder = ["local", "agy", "claude", "codex"]
    var nextOrderSig = nextOrder.join(",")
    if (nextOrderSig !== root.modelOrderSig) {
      root.modelOrderSig = nextOrderSig
      root.modelOrder = nextOrder
    }

    var nextRuntimes = []
    var rawRuntimes = isFresh && Array.isArray(parsed.runtimes) ? parsed.runtimes : []
    for (var r = 0; r < rawRuntimes.length && nextRuntimes.length < 8; r++) {
      var entry = rawRuntimes[r] && typeof rawRuntimes[r] === "object" ? rawRuntimes[r] : {}
      var rid = String(entry.id || "")
      if (validRuntimes.indexOf(rid) === -1) continue
      nextRuntimes.push({
        id: rid,
        available: entry.available === true,
        active: entry.active === true,
        exhausted: entry.exhausted === true,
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

    var nextOptions = []
    var q = isFresh && parsed.question && typeof parsed.question === "object" ? parsed.question : null
    var offered = q && Array.isArray(q.options) ? q.options : []
    for (var o = 0; o < offered.length && nextOptions.length < optionsShown; o++) {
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
    var atMatch = /(?:^|[{,\s])"at"\s*:\s*(\d+)/.exec(raw)
    var at = atMatch ? Number(atMatch[1]) : 0
    var left = at > 0 ? Math.min(root.oldAfter, at + root.oldAfter - Date.now() / 1000) : 0
    var nextFresh = left > 0
    var body = atMatch ? raw.replace(/(^|[{,\s])"at"\s*:\s*\d+/, "$1\"at\":0") : raw
    if (!(nextFresh && root.fresh && body === root.lastStateBody)) {
      var parsed
      try { parsed = JSON.parse(raw) } catch (e) { parsed = {} }
      if (!parsed || typeof parsed !== "object") parsed = {}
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
        root.lastForYouAtMs = 0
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
  readonly property string answering: fresh && said.model && typeof said.model === "object" ? clipped(said.model.name, nameLength) : ""
  readonly property string decisionAnswering: fresh && said.decisionModel && typeof said.decisionModel === "object" ? clipped(said.decisionModel.name, nameLength) : ""
  readonly property string decisionWhere: fresh && said.decisionModel && typeof said.decisionModel === "object" ? clipped(said.decisionModel.where, 16) : ""
  readonly property bool decisionIsLocal: decisionWhere === "local"
  readonly property string decisionChosen: fresh && said.decisionModel && typeof said.decisionModel === "object" ? clipped(said.decisionModel.chosen, 200) : ""
  // What answers, in a line.
  readonly property string answers: {
    if (!fresh) return ""
    var model = said.model
    if (!model || typeof model !== "object") return strings.t("model.none")
    var named = clipped(model.name, nameLength) !== "" ? clipped(model.name, nameLength) : strings.t("model.unnamed")
    return strings.t(model.where === "cloud" ? "model.cloud" : "model.local").arg(named)
  }

  // The card, open or not; the shell closes it by close() on a click
  // anywhere else. `hoverPreview` shows the compact popover (unread replies,
  // questions, For you, update notice); `pinnedForYou` keeps it open after a
  // left click on the For you dot state until dismissed or clicked again.
  property bool popupOpen: false
  property bool hoverPreview: false
  property bool pinnedForYou: false
  readonly property bool hasHoverContent: fresh && (forYouCount > 0 || questionText !== "" || unread || failed || restartNeeded)
  function close() {
    hoverOpenTimer.stop()
    hoverCloseTimer.stop()
    popupOpen = false
    hoverPreview = false
    pinnedForYou = false
  }
  // Unread/asking parallel lanes (excluding the foreground question already shown inline) and in-flight question context,
  // loaded on demand from `ghost status --json` (state.json carries no message prose).
  property var unreadLanes: []
  property string questionSaid: ""
  property var questionDrafts: []
  property bool reachPending: false
  property double lastStatusAtMs: 0
  property double lastForYouAtMs: 0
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
  function loadForYou(force) {
    if (!fresh || loadingForYou.running) return
    if (!force && lastForYouAtMs > 0 && (Date.now() - lastForYouAtMs) < 1000) return
    loadingForYou.running = true
  }
  onQuestionIdChanged: {
    questionSaid = ""
    questionDrafts = []
    if (questionId !== "" && popupOpen) refreshStatus(true)
  }
  onUnreadChanged: {
    if (!unread && !failed) unreadLanes = []
    else if (popupOpen) refreshStatus(true)
  }
  onFailedChanged: {
    if (!unread && !failed) unreadLanes = []
    else if (popupOpen) refreshStatus(true)
  }
  // Whether a phone can reach the ghost is asked of it when the full card
  // opens (or unread lanes when unread/failed/asking), never on a timer.
  property var reach: null
  onPopupOpenChanged: {
    if (popupOpen && fresh) {
      if (hoverPreview) {
        if (forYouCount > 0) loadForYou(false)
        if (unread || failed || questionText !== "") refreshStatus(false)
      } else {
        if (!reaching.running && (lastStatusAtMs === 0 || (Date.now() - lastStatusAtMs) >= 1000)) reach = null
        refreshStatus(false)
      }
    } else if (!popupOpen) {
      hoverOpenTimer.stop()
      hoverCloseTimer.stop()
      hoverPreview = false
      pinnedForYou = false
      arrivedOpen = false
      forYouActionsOpen = false
      forYouError = ""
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
      root.pinnedForYou = false
      root.popupOpen = true
    }
  }
  Timer {
    id: hoverCloseTimer
    interval: 280
    onTriggered: {
      if (root.popupOpen && root.hoverPreview && !root.pinnedForYou && !button.tooltipHovered && !popup.containsMouse) {
        root.close()
      }
    }
  }
  function updateHoverState() {
    if (button.tooltipHovered) {
      hoverCloseTimer.stop()
      if (!root.popupOpen && root.hasHoverContent) {
        if (root.bar && root.bar.activePopout && root.bar.activePopout !== root) return
        if (root.forYouCount > 0) root.loadForYou(false)
        if (root.unread || root.failed || root.questionText !== "") root.refreshStatus(false)
        hoverOpenTimer.restart()
      }
    } else {
      hoverOpenTimer.stop()
      if (root.popupOpen && root.hoverPreview && !root.pinnedForYou && !popup.containsMouse) {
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
      else if (root.popupOpen && root.hoverPreview && !root.pinnedForYou && !button.tooltipHovered) hoverCloseTimer.restart()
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
  readonly property string chosen: fresh && said.model && typeof said.model === "object" ? clipped(said.model.chosen, 200) : ""
  Process {
    id: listing
    command: ["ghost", "model", "list", "--json"]
    stdout: StdioCollector {
      onStreamFinished: {
        var kept = []
        try {
          var listed = JSON.parse(String(text)).models
          for (var i = 0; Array.isArray(listed) && i < listed.length && kept.length < 200; i++) {
            var id = String(listed[i].id || "")
            var name = root.clipped(listed[i].name || id, 120)
            var cloud = listed[i].where === "cloud"
            var rt = root.clipped(listed[i].runtime || "", 16)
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
          var listed = JSON.parse(String(text)).latest
          for (var i = 0; Array.isArray(listed) && i < listed.length && kept.length < 400; i++) {
            var provider = String(listed[i].provider || ""), model = String(listed[i].model || "")
            if (/^[A-Za-z0-9][A-Za-z0-9._:@-]{0,63}$/.test(provider) && /^[A-Za-z0-9@~][A-Za-z0-9._:@\/~-]{0,119}$/.test(model)) kept.push({ provider: provider, model: model })
          }
        } catch (e) { kept = [] }
        root.decisionModels = kept
      }
    }
  }
  // Curated For you items (`ghost for-you --json`), loaded when the card opens, ranked by freshness × importance,
  // with direct Open, visible Ask Ghost prefill, 24h Snooze, Archive (when configured), universal Mark done, Refresh, and Undo ledger.
  property var forYouItems: []
  property var forYouActions: []
  property bool forYouActionsOpen: false
  property int forYouMore: 0
  property bool forYouRefreshing: false
  property string forYouError: ""
  function validForYouAction(name) {
    var clean = String(name || "").trim()
    return ["archive", "spam", "trash", "block"].indexOf(clean) !== -1 ? clean : ""
  }
  function validForYouLoggedAction(name) {
    var clean = String(name || "").trim()
    return clean === "done" ? "done" : validForYouAction(clean)
  }
  function parseForYou(text) {
    var kept = [], logged = [], all = 0
    try {
      var parsed = JSON.parse(String(text))
      var items = parsed.items
      all = Array.isArray(items) ? items.length : 0
      for (var i = 0; i < all && kept.length < 12; i++) {
        var entry = items[i] && typeof items[i] === "object" ? items[i] : {}
        var id = root.clipped(entry.id, 200)
        if (id === "") continue
        var hasOpen = !!(entry.open && typeof entry.open === "object" && typeof entry.open.kind === "string")
        var canArchive = Array.isArray(entry.actions) && entry.actions.indexOf("archive") !== -1
        kept.push({
          id: id,
          kind: root.clipped(entry.kind, 24),
          source: root.clipped(entry.source, 32),
          from: root.clipped(entry.from, 60),
          title: root.clipped(entry.title, 160),
          due: root.clipped(entry.due, 16),
          canOpen: hasOpen,
          canArchive: canArchive
        })
      }
      var actions = parsed.recentActions
      for (var j = 0; Array.isArray(actions) && j < actions.length && logged.length < 8; j++) {
        var act = actions[j] && typeof actions[j] === "object" ? actions[j] : {}
        var actId = root.clipped(act.id, 64)
        var actName = root.validForYouLoggedAction(act.action)
        if (actId === "" || actName === "") continue
        var conf = Math.max(0, Math.min(100, Math.round((Number(act.confidence) || 0) * 100)))
        logged.push({
          id: actId,
          itemId: root.clipped(act.itemId, 200),
          source: root.clipped(act.source, 32),
          action: actName,
          title: root.clipped(act.title, 140),
          confidence: conf,
          evidence: root.clipped(act.evidence, 64),
          dryRun: act.dryRun === true,
          undone: act.undone === true,
          canUndo: act.canUndo === true
        })
      }
    } catch (e) { kept = []; logged = []; all = 0 }
    root.forYouItems = kept
    root.forYouActions = logged
    root.forYouMore = Math.max(0, all - kept.length)
    if (root.popupOpen && root.hoverPreview && !root.hasHoverContent && kept.length === 0 && logged.length === 0) {
      root.close()
    }
  }
  function cleanForYouId(id) {
    var clean = String(id || "").trim()
    if (clean.length === 0 || clean.length > 200 || clean[0] === "-" || /[\x00-\x1f\x7f]/.test(clean)) return ""
    return clean
  }
  onForYouCountChanged: {
    if (forYouCount === 0) {
      forYouItems = []
      forYouMore = 0
      if (popupOpen && !updatingItem.running && itemQueue.length === 0) {
        if (hoverPreview && !hasHoverContent && forYouActions.length === 0) close()
        else loadingForYou.running = true
      }
    } else if (popupOpen) {
      loadingForYou.running = true
    }
  }
  Process {
    id: loadingForYou
    command: ["ghost", "for-you", "--json"]
    stdout: StdioCollector {
      onStreamFinished: {
        root.lastForYouAtMs = Date.now()
        root.parseForYou(text)
      }
    }
  }
  Process {
    id: refreshingForYou
    command: ["ghost", "for-you", "--refresh", "--json"]
    onExited: root.forYouRefreshing = false
    stdout: StdioCollector {
      onStreamFinished: root.parseForYou(text)
    }
  }
  function refreshForYou() {
    if (!fresh || refreshingForYou.running) return
    forYouRefreshing = true
    refreshingForYou.running = true
  }
  Process {
    id: openingForYou
  }
  function openForYou(id) {
    var clean = cleanForYouId(id)
    if (clean === "" || openingForYou.running) return
    popupOpen = false
    openingForYou.command = ["ghost", "for-you", "open", "-q", "--", clean]
    openingForYou.running = true
  }
  property var itemQueue: []
  Process {
    id: updatingItem
    property bool failed: false
    property string lastErr: ""
    stderr: StdioCollector {
      onStreamFinished: {
        updatingItem.lastErr = root.clipped(String(text).replace(/\s+/g, " ").trim(), 160)
        if (updatingItem.failed && updatingItem.lastErr !== "") root.forYouError = updatingItem.lastErr
      }
    }
    onExited: function(code) {
      updatingItem.failed = code !== 0
      if (code !== 0) {
        root.forYouError = updatingItem.lastErr || ("Action failed (exit " + code + ")")
      }
      if (root.itemQueue.length > 0) {
        root.drainItemQueue()
      } else if (root.popupOpen) {
        loadingForYou.running = true
      }
    }
  }
  function drainItemQueue() {
    if (updatingItem.running || itemQueue.length === 0) return
    var next = itemQueue[0]
    itemQueue = itemQueue.slice(1)
    updatingItem.failed = false
    updatingItem.lastErr = ""
    updatingItem.command = next.op === "snooze"
      ? ["ghost", "for-you", "snooze", "-q", "--", next.id]
      : next.op === "archive"
        ? ["ghost", "for-you", "act", "-q", "--", next.id, "archive"]
        : ["ghost", "for-you", "done", "-q", "--", next.id]
    updatingItem.running = true
  }
  function queueForYou(id, op) {
    var clean = cleanForYouId(id)
    if (clean === "") return
    forYouError = ""
    root.forYouItems = root.forYouItems.filter(function(item) { return item.id !== clean })
    itemQueue = itemQueue.concat([{ id: clean, op: op }])
    drainItemQueue()
  }
  function doneForYou(id) { queueForYou(id, "done") }
  function archiveForYou(id) { queueForYou(id, "archive") }
  function snoozeForYou(id) { queueForYou(id, "snooze") }
  Process {
    id: actingForYou
    property bool failed: false
    property string lastErr: ""
    stderr: StdioCollector {
      onStreamFinished: {
        actingForYou.lastErr = root.clipped(String(text).replace(/\s+/g, " ").trim(), 160)
        if (actingForYou.failed && actingForYou.lastErr !== "") root.forYouError = actingForYou.lastErr
      }
    }
    onExited: function(code) {
      actingForYou.failed = code !== 0
      if (code !== 0) {
        root.forYouError = actingForYou.lastErr || ("Action failed (exit " + code + ")")
      } else {
        root.forYouError = ""
      }
      if (root.popupOpen) loadingForYou.running = true
    }
  }
  function actForYou(id, action) {
    var cleanId = cleanForYouId(id)
    var cleanAction = validForYouAction(action)
    if (cleanId === "" || cleanAction === "" || actingForYou.running) return
    forYouError = ""
    actingForYou.failed = false
    actingForYou.lastErr = ""
    actingForYou.command = ["ghost", "for-you", "act", "-q", "--", cleanId, cleanAction]
    actingForYou.running = true
  }
  Process {
    id: undoingForYou
    property bool failed: false
    property string lastErr: ""
    stderr: StdioCollector {
      onStreamFinished: {
        undoingForYou.lastErr = root.clipped(String(text).replace(/\s+/g, " ").trim(), 160)
        if (undoingForYou.failed && undoingForYou.lastErr !== "") root.forYouError = undoingForYou.lastErr
      }
    }
    onExited: function(code) {
      undoingForYou.failed = code !== 0
      if (code !== 0) {
        root.forYouError = undoingForYou.lastErr || ("Undo failed (exit " + code + ")")
      } else {
        root.forYouError = ""
      }
      if (root.popupOpen) loadingForYou.running = true
    }
  }
  function undoForYou(actionId) {
    var clean = cleanForYouId(actionId)
    if (clean === "" || undoingForYou.running) return
    forYouError = ""
    undoingForYou.failed = false
    undoingForYou.lastErr = ""
    undoingForYou.command = ["ghost", "for-you", "undo", "-q", "--", clean]
    undoingForYou.running = true
  }
  // Launch Ghost's built-in For you review in a parallel aside lane (`ghost help review` preps safely
  // and asks once via ask_question before sending or mutating anything). Static prompt only: never interpolates item text.
  readonly property bool forYouHandling: handlingForYou.running
  Process {
    id: handlingForYou
    property string lastErr: ""
    stderr: StdioCollector {
      onStreamFinished: {
        var msg = String(text || "").trim().replace(/\s+/g, " ")
        if (msg !== "") handlingForYou.lastErr = root.clipped(msg, 160)
      }
    }
    onExited: function(code) {
      if (code !== 0) {
        root.forYouError = handlingForYou.lastErr || ("Handle all failed (exit " + code + ")")
      } else {
        root.forYouError = ""
      }
      if (root.popupOpen) loadingForYou.running = true
    }
  }
  function handleAllForYou() {
    if (!fresh || forYouCount <= 0 || answering === "" || handlingForYou.running) return
    forYouError = ""
    handlingForYou.lastErr = ""
    close()
    handlingForYou.command = ["ghost", "say", "--aside", "-q", "--", "Handle all For you items: follow `ghost help review`."]
    handlingForYou.running = true
  }
  // Open ghost-bar prefilled with only the validated item id so the owner states what to do
  // without ever placing untrusted item text into a command or auto-sending a prompt.
  Process { id: launchingBar }
  function prefillForYou(id) {
    var cleanId = cleanForYouId(id)
    if (cleanId === "") return
    close()
    launchingBar.running = false
    launchingBar.command = ["ghost-bar", "--prefill", "Regarding For you item " + cleanId + ": "]
    launchingBar.running = true
  }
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

  // What arrived and waits, asked of ghostd (through `ghost inbox`) when the card's line of it is clicked, never
  // on a timer: who each is from and its first line, other people's words, eight of them at most.
  property var arrived: []
  property int arrivedMore: 0
  property bool arrivedOpen: false
  function toggleArrived() {
    arrivedOpen = !arrivedOpen
    if (arrivedOpen) asking.running = true
  }
  onWaitingChanged: {
    if (waiting === 0) {
      arrivedOpen = false
      arrived = []
    } else if (arrivedOpen) {
      asking.running = true
    }
  }
  Process {
    id: asking
    command: ["ghost", "inbox", "--json"]
    stdout: StdioCollector {
      onStreamFinished: {
        var kept = [], all = 0
        try {
          var items = JSON.parse(String(text)).items
          all = Array.isArray(items) ? items.length : 0
          for (var i = Math.max(0, all - 8); i < all; i++) {
            var item = items[i] && typeof items[i] === "object" ? items[i] : {}
            kept.push({ source: root.clipped(item.source, 32), from: root.clipped(item.from, 80), line: root.clipped(item.line, 160) })
          }
        } catch (e) { kept = []; all = 0 }
        root.arrived = kept
        root.arrivedMore = Math.max(0, all - kept.length)
      }
    }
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
      if (validRuntimes.indexOf(order[i]) === -1) return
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
  function parseReplies(status) {
    var conv = status && typeof status.conversation === "object" && status.conversation ? status.conversation : {}
    var active = Array.isArray(conv.activeLanes) ? conv.activeLanes : []
    var activeSet = {}
    var rows = []
    var saidForQuestion = ""
    var draftsForQuestion = []
    for (var i = 0; i < active.length && rows.length < 6; i++) {
      var a = active[i] && typeof active[i] === "object" ? active[i] : {}
      var lid = root.cleanLaneId(a.lane)
      if (lid === "") continue
      activeSet[lid] = true
      if (a.question && typeof a.question === "object") {
        var qid = root.clipped(a.question.id, 128)
        // Skip the foreground question already rendered inline in the "It asks" card; capture its in-flight prose/drafts instead.
        if (qid !== "" && qid === root.questionId) {
          saidForQuestion = root.formatQuestionContext(a.questionSaid || a.said || "")
          var rawDrafts = Array.isArray(a.drafts) ? a.drafts : (a.draft && typeof a.draft === "object" ? [a.draft] : [])
          for (var k = 0; k < rawDrafts.length && draftsForQuestion.length < 8; k++) {
            var d = rawDrafts[k] && typeof rawDrafts[k] === "object" ? rawDrafts[k] : null
            if (!d) continue
            var dApp = String(d.app || "").trim()
            var dId = String(d.id || "").trim()
            var dText = root.clipped(d.text || "", root.contextLength)
            if (["wacli", "tgcli", "sigcli", "cloudmail", "icloud"].indexOf(dApp) >= 0 && dId !== "" && dId.length <= 1000 && !dId.startsWith("-") && !/[\x00-\x1f\x7f]/.test(dId) && dText !== "") {
              draftsForQuestion.push({ app: dApp, id: dId, title: root.clipped(d.title || dApp, 80), text: dText })
            }
          }
          continue
        }
        rows.push({
          lane: lid,
          title: root.clipped(a.asked || lid, 80),
          preview: root.clipped(a.question.text || strings.t("state.asking"), 120),
          failed: false,
          asking: true
        })
      }
    }
    var unreadList = Array.isArray(conv.unreadLanes) ? conv.unreadLanes : []
    for (var j = 0; j < unreadList.length && rows.length < 6; j++) {
      var u = unreadList[j] && typeof unreadList[j] === "object" ? unreadList[j] : {}
      var ulid = root.cleanLaneId(u.lane)
      if (ulid === "" || activeSet[ulid]) continue
      rows.push({
        lane: ulid,
        title: root.clipped(u.title || ulid, 80),
        preview: root.clipped(u.preview || "", 120),
        failed: u.failed === true,
        asking: false
      })
    }
    root.questionSaid = saidForQuestion
    root.questionDrafts = draftsForQuestion
    root.unreadLanes = rows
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
        try {
          var status = JSON.parse(String(text))
          var remote = status && typeof status.remote === "object" && status.remote ? status.remote : {}
          var app = remote.app && typeof remote.app === "object" ? remote.app : {}
          root.reach = {
            on: remote.state === "on",
            host: root.clipped(remote.hostname, 253),
            link: /^https:\/\//.test(String(app.url || "")) ? root.clipped(app.url, 400) : ""
          }
          root.parseReplies(status)
        } catch (e) {
          root.reach = { on: false, host: "", link: "" }
          root.questionSaid = ""
          root.questionDrafts = []
          root.unreadLanes = []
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
  Process { id: stopping; command: ["ghost", "stop", "-q"] }
  function stop() { stopping.running = true }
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
    // Breathing yellow while working, full urgent red for conversation attention (asking, unread, error),
    // and neutral foreground with a corner red dot when curated For you items wait while chat is idle.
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
          root.pinnedForYou = false
          root.hoverPreview = false
        } else {
          root.pinnedForYou = false
          root.hoverPreview = false
          root.popupOpen = !root.popupOpen
        }
      } else if (mouseButton === Qt.LeftButton) {
        if (root.forYouWaiting) {
          if (root.popupOpen && root.hoverPreview && root.pinnedForYou) {
            root.close()
          } else {
            root.hoverPreview = true
            root.pinnedForYou = true
            root.popupOpen = true
          }
        } else {
          root.summon()
        }
      }
    }

    Item {
      anchors.centerIn: parent
      width: button.iconPaintedWidth > 0 ? button.iconPaintedWidth : Style.bar.iconSize
      height: button.iconPaintedHeight > 0 ? button.iconPaintedHeight : Style.bar.iconSize
      scale: button.pressScale

      Rectangle {
        id: forYouDot
        readonly property real size: Math.max(4, Math.round(Style.bar.iconSize * 0.34))
        width: size
        height: size
        radius: width / 2
        anchors.top: parent.top
        anchors.topMargin: -Math.round(size * 0.45)
        anchors.right: parent.right
        anchors.rightMargin: -Math.round(size * 0.85)
        color: root.bar ? root.bar.urgent : Commons.Color.urgent
        opacity: root.forYouWaiting ? 1 : 0
        visible: opacity > 0
        Behavior on opacity {
          NumberAnimation { duration: Style.duration(160); easing.type: Easing.OutCubic }
        }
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
    triggerMode: root.hoverPreview && !root.pinnedForYou ? "hover" : "click"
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
