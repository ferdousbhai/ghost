// Ghost in the bar: at rest, working, or lit when it has a question for
// you, paired with a filtered For you count badge when items need attention.
// ghostd says how it stands in one small file in the session's runtime
// directory, whenever that changes and every half minute, and this watches
// the file: nothing here asks the daemon, and nothing here polls. A file
// gone old means the daemon is gone.
//
// A click on the ghost summons the bar's prompt (ghost-bar). Clicking the
// For you badge or right-clicking drops a card (Card.qml): what answers,
// what it is doing with Stop, its question with the answers to pick from,
// the grouped For you hub (open, tick reminders, Ask Ghost, dismiss),
// choosing or adding a model/provider, and whether a phone can reach it.
// It shows no word of the conversation but an open question.
import QtQuick
import Quickshell
import Quickshell.Io
import qs.Commons
import qs.Commons as Commons
import qs.Ui

BarWidget {
  id: root
  moduleName: "ferdousbhai.ghost"
  implicitWidth: strip.implicitWidth
  implicitHeight: strip.implicitHeight

  // ghostd says the same again every 30 seconds; a file this old, in
  // seconds, was left by one that was killed.
  readonly property int oldAfter: 120
  // Where the file is; a preview of the widget points it elsewhere.
  property string folder: Quickshell.env("XDG_RUNTIME_DIR") ? Quickshell.env("XDG_RUNTIME_DIR") + "/ghost" : ""
  // The file is only a file, and a question is the model's words: neither
  // is trusted to be short.
  readonly property int nameLength: 64
  readonly property int lineLength: 200
  readonly property int questionLength: 600
  readonly property int optionsShown: 8

  // What ghostd last said: { at, inbox, forYou, model: false | { where, name },
  // decisionModel: false | { where, name, chosen },
  // running, doing, question: null | { text, options: [{ label,
  // description? }] }, unread, workers, restartNeeded }.
  property var said: ({})
  property bool fresh: false

  function clipped(value, length) {
    return typeof value === "string" ? value.slice(0, length) : ""
  }
  // Words a model or a command wrote, for the bar's tooltip, which may read its text as markup: with no
  // angle bracket there is no tag to read.
  function unmarked(text) {
    return String(text).replace(/</g, "\u2039").replace(/>/g, "\u203a")
  }
  readonly property bool running: fresh && said.running === true
  readonly property string doing: fresh ? clipped(said.doing, lineLength) : ""
  readonly property bool unread: fresh && said.unread === true
  // How many things arrived and wait for the owner's next message to the ghost.
  readonly property int waiting: fresh ? Math.max(0, Math.min(999, Math.floor(Number(said.inbox) || 0))) : 0
  // How many curated items are in For you (`ghost for-you`).
  readonly property int forYouCount: fresh ? Math.max(0, Math.min(999, Math.floor(Number(said.forYou) || 0))) : 0
  // How many workers the ghost started run on in the background (`ghost status` lists them).
  readonly property int workers: fresh ? Math.max(0, Math.min(99, Math.floor(Number(said.workers) || 0))) : 0
  // The ghostd binary on disk is newer than the running daemon.
  readonly property bool restartNeeded: fresh && said.restartNeeded === true
  readonly property var question: fresh && said.question && typeof said.question === "object" ? said.question : null
  readonly property string questionText: question ? clipped(question.text, questionLength) : ""
  // The answers offered: { label, description }.
  readonly property var options: {
    var out = []
    var offered = question && Array.isArray(question.options) ? question.options : []
    for (let i = 0; i < offered.length && out.length < optionsShown; i++) {
      const label = offered[i] ? clipped(offered[i].label, lineLength) : ""
      if (label !== "") out.push({ label: label, description: clipped(offered[i].description, lineLength) })
    }
    return out
  }
  // away: no daemon. asking: it waits on you. working: a turn runs.
  // unread: it answered and you have not looked. idle: at rest.
  readonly property string state_: !fresh ? "away" : questionText !== "" ? "asking" : running ? "working" : unread ? "unread" : "idle"

  function read(text) {
    try { root.said = JSON.parse(text) } catch (e) { root.said = {} }
    if (!root.said || typeof root.said !== "object") root.said = {}
    var left = Number(root.said.at) > 0 ? Math.min(root.oldAfter, Number(root.said.at) + root.oldAfter - Date.now() / 1000) : 0
    root.fresh = left > 0
    // Nothing tells of a daemon that was killed, so the file's own age has
    // to: one timer, set for the moment it goes old, which a living
    // daemon's next word sets again long before it runs out.
    if (root.fresh) {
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
    command: ["mkdir", "-p", "-m", "700", root.folder]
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
  readonly property string modelWhere: fresh && said.model && typeof said.model === "object" ? clipped(said.model.where, 16) : ""
  readonly property bool isLocal: modelWhere === "local"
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
  // anywhere else.
  property bool popupOpen: false
  function close() { popupOpen = false }
  // Whether a phone can reach the ghost is asked of it when the card opens,
  // never on a timer: it means asking Tailscale.
  property var reach: null
  onPopupOpenChanged: {
    if (popupOpen && fresh) {
      reach = null
      reaching.running = true
      loadingForYou.running = true
    } else if (!popupOpen) {
      arrivedOpen = false
      forYouActionsOpen = false
    }
  }
  function loadModels() {
    if (fresh) listing.running = true
  }
  function loadDecisionModels() {
    if (fresh) listingDecisions.running = true
  }

  // The models the owner can choose from, asked through `ghost model list` when the card opens: those of
  // signed-in providers, each `{ provider, model }`. A name is
  // letters, digits and a few signs, or it is not kept: it becomes an argument of `ghost model`.
  property var models: []
  // The cloud model the owner named, as `<provider>/<model>`; "" when a local model answers.
  readonly property string chosen: fresh && said.model && typeof said.model === "object" ? clipped(said.model.chosen, 200) : ""
  // Signed-in providers in order, and the one whose models the card shows.
  readonly property var providers: {
    var seen = []
    for (var i = 0; i < models.length; i++) if (seen.indexOf(models[i].provider) === -1) seen.push(models[i].provider)
    return seen
  }
  property string provider: ""
  readonly property string showing: provider !== "" && providers.indexOf(provider) !== -1 ? provider
    : chosen.indexOf("/") > 0 && providers.indexOf(chosen.slice(0, chosen.indexOf("/"))) !== -1 ? chosen.slice(0, chosen.indexOf("/"))
    : providers.length > 0 ? providers[0] : ""
  // A provider's models, the latest version of each, in pi's own order, with the one in use before them.
  function modelsOf(name) {
    var out = []
    for (var i = 0; i < models.length; i++) if (models[i].provider === name) out.push(models[i].model)
    // The one in use, though it be an earlier version than the list offers.
    if (chosen.indexOf(name + "/") === 0) {
      var used = chosen.slice(name.length + 1), at = out.indexOf(used)
      if (at > 0) out.splice(at, 1)
      if (at !== 0) out.unshift(used)
    }
    return out
  }
  Process {
    id: listing
    command: ["ghost", "model", "list", "--json"]
    stdout: StdioCollector {
      onStreamFinished: {
        var kept = []
        try {
          // The latest version of each model: the card's list is short, and `ghost model list` has every one.
          var listed = JSON.parse(String(text)).latest
          for (var i = 0; Array.isArray(listed) && i < listed.length && kept.length < 400; i++) {
            var provider = String(listed[i].provider || ""), model = String(listed[i].model || "")
            if (/^[A-Za-z0-9][A-Za-z0-9._:@-]{0,63}$/.test(provider) && /^[A-Za-z0-9@~][A-Za-z0-9._:@\/~-]{0,119}$/.test(model)) kept.push({ provider: provider, model: model })
          }
        } catch (e) { kept = [] }
        root.models = kept
      }
    }
  }
  // Available decision models (reachable local llama.cpp models + signed-in cloud classifiers), asked through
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
  // Every valid provider, with whether it is signed in: asked via `ghost model providers --json`.
  property var allProviders: []
  property bool loadingProviders: false
  function loadProviders() {
    loadingProviders = true
    probingProviders.running = true
  }
  Process {
    id: probingProviders
    command: ["ghost", "model", "providers", "--json"]
    onExited: root.loadingProviders = false
    stdout: StdioCollector {
      onStreamFinished: {
        var kept = []
        try {
          var listed = JSON.parse(String(text)).providers
          for (var i = 0; Array.isArray(listed) && i < listed.length && kept.length < 200; i++) {
            var name = String(listed[i].provider || "")
            if (/^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/.test(name)) kept.push({ provider: name, signedIn: listed[i].signedIn === true })
          }
        } catch (e) { kept = [] }
        root.allProviders = kept
        root.loadingProviders = false
      }
    }
  }
  // Curated For you items (`ghost for-you --json`), loaded when the card opens, grouped into Needs you vs FYI & Workers,
  // with direct Open, in-place Reminder ticking, 1-click source actions, Ask Ghost, Refresh, Dismiss, and Undo ledger.
  property var forYouItems: []
  property var forYouActions: []
  property bool forYouActionsOpen: false
  property int forYouMore: 0
  property bool forYouRefreshing: false
  function isForYouUrgent(item) {
    return item.action === "handle" || item.priority >= 2.5 || item.due !== ""
  }
  readonly property var forYouNeeds: forYouItems.filter(function(item) { return root.isForYouUrgent(item) })
  readonly property var forYouRest: forYouItems.filter(function(item) { return !root.isForYouUrgent(item) })
  function validForYouAction(name) {
    var clean = String(name || "").trim()
    return ["archive", "spam", "trash", "block"].indexOf(clean) !== -1 ? clean : ""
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
        var prio = Number(entry.priority)
        kept.push({
          id: id,
          kind: root.clipped(entry.kind, 24),
          source: root.clipped(entry.source, 32),
          action: root.clipped(entry.action, 24),
          recommendedAction: root.validForYouAction(entry.recommendedAction),
          from: root.clipped(entry.from, 60),
          title: root.clipped(entry.title, 160),
          due: root.clipped(entry.due, 16),
          priority: isNaN(prio) ? 1.0 : prio,
          canOpen: hasOpen,
          canTick: entry.kind === "reminder"
        })
      }
      var actions = parsed.recentActions
      for (var j = 0; Array.isArray(actions) && j < actions.length && logged.length < 8; j++) {
        var act = actions[j] && typeof actions[j] === "object" ? actions[j] : {}
        var actId = root.clipped(act.id, 64)
        var actName = root.validForYouAction(act.action)
        if (actId === "" || actName === "") continue
        var conf = Math.max(0, Math.min(100, Math.round((Number(act.confidence) || 0) * 100)))
        logged.push({
          id: actId,
          itemId: root.clipped(act.itemId, 200),
          source: root.clipped(act.source, 32),
          action: actName,
          title: root.clipped(act.title, 140),
          confidence: conf,
          dryRun: act.dryRun === true,
          undone: act.undone === true,
          canUndo: act.canUndo === true
        })
      }
    } catch (e) { kept = []; logged = []; all = 0 }
    root.forYouItems = kept
    root.forYouActions = logged
    root.forYouMore = Math.max(0, all - kept.length)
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
    } else if (popupOpen) {
      loadingForYou.running = true
    }
  }
  Process {
    id: loadingForYou
    command: ["ghost", "for-you", "--json"]
    stdout: StdioCollector {
      onStreamFinished: root.parseForYou(text)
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
  Process {
    id: completingForYou
    onExited: if (root.popupOpen) loadingForYou.running = true
  }
  function completeForYou(id) {
    var clean = cleanForYouId(id)
    if (clean === "" || completingForYou.running) return
    completingForYou.command = ["ghost", "for-you", "done", "-q", "--", clean]
    completingForYou.running = true
  }
  Process {
    id: actingForYou
    onExited: if (root.popupOpen) loadingForYou.running = true
  }
  function actForYou(id, action) {
    var cleanId = cleanForYouId(id)
    var cleanAction = validForYouAction(action)
    if (cleanId === "" || cleanAction === "" || actingForYou.running) return
    actingForYou.command = ["ghost", "for-you", "act", "-q", "--", cleanId, cleanAction]
    actingForYou.running = true
  }
  Process {
    id: undoingForYou
    onExited: if (root.popupOpen) loadingForYou.running = true
  }
  function undoForYou(actionId) {
    var clean = cleanForYouId(actionId)
    if (clean === "" || undoingForYou.running) return
    undoingForYou.command = ["ghost", "for-you", "undo", "-q", "--", clean]
    undoingForYou.running = true
  }
  Process {
    id: dismissingForYou
    onExited: if (root.popupOpen) loadingForYou.running = true
  }
  function dismissForYou(id) {
    var clean = cleanForYouId(id)
    if (clean === "" || dismissingForYou.running) return
    dismissingForYou.command = ["ghost", "for-you", "dismiss", "-q", "--", clean]
    dismissingForYou.running = true
  }
  // Ask Ghost about a curated item without ever placing untrusted item text into a command or owner prompt:
  // only the validated item id is passed, and Ghost receives the item in `<for-you>` data.
  function askForYou(id) {
    var cleanId = cleanForYouId(id)
    if (cleanId === "" || saying.running) return
    popupOpen = false
    saying.command = ["ghost", "say", "-q", "--", "Handle For you item: " + cleanId]
    saying.running = true
    if (root.bar) root.bar.run("ghost-bar")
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
  function choose(provider, model) {
    var cleanProvider = String(provider), cleanModel = String(model)
    if (!/^[A-Za-z0-9][A-Za-z0-9._:@-]{0,63}$/.test(cleanProvider) || !/^[A-Za-z0-9@~][A-Za-z0-9._:@\/~-]{0,119}$/.test(cleanModel)) return
    choosing.running = false
    choosing.command = ["ghost", "model", "-q", "--", cleanProvider + "/" + cleanModel]
    choosing.running = true
  }
  function chooseLocal() {
    choosing.running = false
    choosing.command = ["ghost", "model", "-q", "local"]
    choosing.running = true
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
  // Provider sign-in runs in a floating terminal so secrets never pass through QML or ghostd.
  Process {
    id: loggingIn
    onExited: {
      listing.running = true
      listingDecisions.running = true
      root.loadProviders()
    }
  }
  function loginProvider(name) {
    var clean = String(name)
    if (!/^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/.test(clean) || loggingIn.running) return
    popupOpen = false
    loggingIn.command = ["omarchy-launch-floating-terminal-with-presentation", "ghost", "model", "login", "--", clean]
    loggingIn.running = true
  }
  Process {
    id: loggingOut
    onExited: {
      listing.running = true
      listingDecisions.running = true
      root.loadProviders()
    }
  }
  function logoutProvider(name) {
    var clean = String(name)
    if (!/^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/.test(clean) || loggingOut.running) return
    loggingOut.command = ["ghost", "model", "logout", "-q", "--", clean]
    loggingOut.running = true
  }
  Process {
    id: reaching
    command: ["ghost", "status", "--json"]
    stdout: StdioCollector {
      onStreamFinished: {
        try {
          var status = JSON.parse(String(text))
          var remote = status && typeof status.remote === "object" && status.remote ? status.remote : {}
          var app = remote.app && typeof remote.app === "object" ? remote.app : {}
          root.reach = {
            on: remote.state === "on",
            host: root.clipped(remote.hostname, 253),
            link: /^https:\/\//.test(String(app.url || "")) ? root.clipped(app.url, 400) : ""
          }
        } catch (e) {
          root.reach = { on: false, host: "", link: "" }
        }
      }
    }
  }

  // What the card's buttons run. Nothing the model or a file wrote is ever
  // part of a shell's line: each is its own argument, handed over whole.
  function summon() {
    popupOpen = false
    if (root.bar) root.bar.run("ghost-bar")
  }
  Process { id: saying }
  function answer(label) {
    if (saying.running) return
    popupOpen = false
    saying.command = ["ghost", "say", "-q", "--", String(label)]
    saying.running = true
  }
  Process { id: stopping; command: ["ghost", "stop", "-q"] }
  function stop() { stopping.running = true }
  Process { id: restarting; command: ["systemctl", "--user", "restart", "ghostd.service"] }
  function restart() {
    popupOpen = false
    restarting.running = true
  }
  Process { id: copying }
  function copyLink() {
    if (!reach || reach.link === "") return
    copying.command = ["wl-copy", reach.link]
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

  Grid {
    id: strip
    anchors.fill: parent
    columns: root.bar && root.bar.vertical ? 1 : 2
    spacing: 0

    WidgetButton {
      id: button
      bar: root.bar
      // The ghost; in outline while it works; struck through when there is none.
      text: root.state_ === "away" ? "󰧵" : root.state_ === "working" ? "󱙝" : "󰊠"
      // Lit in the theme's yellow while it works, as a working agent is in herdr on the terminal's own palette,
      // and in the bar's active colour, as the Agents widget turns, when it waits on you: it asks, or it has answered.
      // While it works the yellow breathes, so a glance tells working from waiting without reading a colour.
      active: root.state_ === "working" || root.state_ === "asking" || root.state_ === "unread"
      activeColor: root.state_ === "working"
        ? Qt.rgba(Commons.Color.warning.r, Commons.Color.warning.g, Commons.Color.warning.b, root.breath)
        : (root.bar ? root.bar.urgent : Commons.Color.urgent)
      dimmed: root.state_ === "away"
      // While it works, what it is doing: the command it runs, or the line it is thinking or writing.
      // At rest there is nothing to say but what a click does.
      // Workers running in the background and a pending daemon restart lead it, whatever the ghost itself is doing.
      tooltipText: (root.workers > 0 ? strings.tn("workers", root.workers).arg(root.workers) + "\n" : "")
        + (root.restartNeeded ? strings.t("tooltip.restart") + "\n" : "")
        + (root.state_ === "working" && root.doing !== "" ? root.unmarked(root.doing)
        : root.state_ === "idle" ? strings.t("tooltip.rest") : strings.t("tooltip.hint").arg(root.standing))
      onPressed: function(mouseButton) {
        if (mouseButton === Qt.RightButton) root.popupOpen = !root.popupOpen
        else if (mouseButton === Qt.LeftButton) root.summon()
      }
    }

    WidgetButton {
      id: forYouBadge
      bar: root.bar
      text: root.forYouCount > 0 ? Commons.I18n.formatNumber(root.forYouCount) : ""
      horizontalMargin: 4
      active: root.forYouCount > 0
      activeColor: root.bar ? root.bar.urgent : Commons.Color.urgent
      tooltipText: root.forYouCount > 0 ? strings.tn("card.foryou", root.forYouCount).arg(Commons.I18n.formatNumber(root.forYouCount)) : ""
      onPressed: function(mouseButton) {
        if (mouseButton === Qt.LeftButton || mouseButton === Qt.RightButton) root.popupOpen = !root.popupOpen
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
    contentWidth: popup.fittedContentWidth(Style.space(360))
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
