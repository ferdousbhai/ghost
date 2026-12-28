// The ghost is ready: a ring of light round every screen's edges, lit from
// the bottom centre where its bar is, flowing for a few seconds and gone.
//
// It plays once when a turn ends with something for the owner, an answer
// not yet looked at or a question, and at no other time: nothing is drawn
// and nothing runs between turns. It takes no input, so the desktop under
// it works as if it were not there, and it does not play at all when
// Omarchy's animations are turned off.
//
// Like the widget it asks the daemon nothing: it reads the file ghostd
// keeps, $XDG_RUNTIME_DIR/ghost/state.json.
import QtQuick
import Quickshell
import Quickshell.Io
import Quickshell.Wayland
import qs.Commons
import qs.Commons as Commons

Item {
  id: root

  readonly property string folder: Quickshell.env("XDG_RUNTIME_DIR") ? Quickshell.env("XDG_RUNTIME_DIR") + "/ghost" : ""
  // A file older than this is a daemon that is gone, as the widget reads it.
  readonly property int oldAfter: 120
  readonly property int maxStateBytes: 131072

  // Whether a turn was running at the last word from ghostd; null before the first.
  property var wasRunning: null
  // Last open question id so a mid-turn `ask_question` opening while still running triggers the ring too.
  property string lastQuestionId: ""

  // How much of the ring shows (0 dark, 1 full), how far its two fronts have
  // run from where it was lit (0..1), how bright their heads are, and the
  // colours' turn round the ring.
  property real strength: 0
  property real front: 1
  property real flare: 0
  property real phase: 0
  readonly property bool lit: strength > 0.01 || flare > 0.01

  // Ghost's warm honey-amber palette flowing round the ring: soft gold,
  // warm honey, deep amber, and urgent coral-red.
  readonly property var palette: [
    Qt.color("#e0af68"),
    Commons.Color.warning,
    Qt.color("#c88a3b"),
    Commons.Color.urgent
  ]

  function read(text) {
    var raw = String(text || "")
    var said = {}
    if (raw.length <= root.maxStateBytes) {
      try { said = raw !== "" ? JSON.parse(raw) : {} } catch (e) { said = {} }
    }
    if (!said || typeof said !== "object" || Array.isArray(said)) said = {}
    var fresh = Number(said.at) > 0 && Number(said.at) + root.oldAfter > Date.now() / 1000
    var running = fresh && said.running === true
    var questionId = fresh && said.question && typeof said.question === "object" && !Array.isArray(said.question) && typeof said.question.id === "string"
      ? said.question.id : ""
    var waiting = fresh && (said.unread === true || said.failed === true || questionId !== "")
    // Fire when a turn finishes with unread output/error, or when a new mid-turn question opens while running.
    var newQuestion = questionId !== "" && questionId !== root.lastQuestionId
    if ((root.wasRunning === true && !running && waiting) || newQuestion) settled.restart()
    root.wasRunning = running
    root.lastQuestionId = questionId
    root.waiting = waiting
  }
  property bool waiting: false

  FileView {
    id: view
    path: root.folder !== "" ? root.folder + "/state.json" : ""
    watchChanges: root.folder !== ""
    printErrors: false
    onLoaded: root.read(view.text())
    onLoadFailed: root.read("")
    onFileChanged: reload()
  }

  // Ensure the runtime directory exists before watching, even if Glow loads before ghostd or Widget.
  Process {
    running: root.folder !== ""
    command: ["mkdir", "-p", "-m", "700", "--", root.folder]
    onExited: view.reload()
  }

  Timer {
    id: settled
    interval: 700
    onTriggered: if (root.waiting && Style.duration(1) > 0) glow.restart()
  }

  SequentialAnimation {
    id: glow
    PropertyAction { target: root; properties: "front,flare,strength"; value: 0 }
    // Lit from one point, the two fronts run round to meet opposite it.
    ParallelAnimation {
      NumberAnimation { target: root; property: "strength"; to: 0.85; duration: 400; easing.type: Easing.OutCubic }
      NumberAnimation { target: root; property: "front"; to: 1; duration: 950; easing.type: Easing.OutQuad }
      NumberAnimation { target: root; property: "flare"; to: 1; duration: 180; easing.type: Easing.OutQuad }
    }
    NumberAnimation { target: root; property: "flare"; to: 0; duration: 650; easing.type: Easing.InOutSine }
    PauseAnimation { duration: 2200 }
    NumberAnimation { target: root; property: "strength"; to: 0; duration: 1400; easing.type: Easing.InOutSine }
  }

  NumberAnimation on phase {
    from: 0; to: 1
    loops: Animation.Infinite
    duration: 6000
    running: root.lit
  }

  // The ring as one line round the screen, clockwise from the top left
  // corner: a point on an edge is its distance `s` along it.
  function ringAt(edge, u, width, height) {
    if (edge === "top") return u
    if (edge === "right") return width + u
    if (edge === "bottom") return width + height + (width - u)
    return 2 * width + height + (height - u)
  }
  function mix(a, b, t) {
    return Qt.rgba(a.r + (b.r - a.r) * t, a.g + (b.g - a.g) * t, a.b + (b.b - a.b) * t, 1)
  }
  function paletteAt(t) {
    var scaled = (((t % 1) + 1) % 1) * root.palette.length
    var index = Math.floor(scaled)
    return mix(root.palette[index], root.palette[(index + 1) % root.palette.length], scaled - index)
  }
  // The light at `s`: lit where the fronts have reached, with a bright head on each front.
  function glowAt(s, perimeter, from) {
    var d = Math.abs(s - from) % perimeter
    d = Math.min(d, perimeter - d) / (perimeter / 2)
    var litHere = Math.max(0, Math.min(1, (root.front * 1.12 - d) / 0.12))
    var head = root.flare * Math.exp(-Math.pow((root.front * 1.12 - d) / 0.06, 2))
    var colour = mix(paletteAt(s / perimeter * 2 + root.phase), Qt.rgba(1, 1, 1, 1), Math.min(1, head) * 0.65)
    return Qt.rgba(colour.r, colour.g, colour.b, Math.max(litHere, Math.min(1, head)))
  }

  Variants {
    model: Quickshell.screens

    Scope {
      id: onScreen
      required property var modelData

      Variants {
        model: ["top", "right", "bottom", "left"]

        // One edge's stretch of the ring, a thin surface of its own: Qt
        // repaints a whole window for any change, and the colours flow for
        // as long as the ring is up.
        PanelWindow {
          id: edgeWindow
          required property string modelData
          readonly property string edge: modelData
          readonly property bool horizontal: edge === "top" || edge === "bottom"
          readonly property bool fromStart: edge === "top" || edge === "left"
          readonly property real across: onScreen.modelData.width
          readonly property real down: onScreen.modelData.height
          readonly property real length: horizontal ? across : down
          readonly property real perimeter: 2 * (across + down)
          // Lit from the bottom centre, where the ghost's bar is.
          readonly property real from: across + down + across / 2
          // How far into the screen the light reaches, as a share of the surface.
          readonly property real reach: Math.min(1, root.strength + root.flare * 0.5)

          screen: onScreen.modelData
          visible: root.lit
          color: "transparent"
          anchors {
            top: edgeWindow.edge !== "bottom"
            bottom: edgeWindow.edge !== "top"
            left: edgeWindow.edge !== "right"
            right: edgeWindow.edge !== "left"
          }
          implicitWidth: horizontal ? 0 : Style.space(44)
          implicitHeight: horizontal ? Style.space(44) : 0
          exclusionMode: ExclusionMode.Ignore
          mask: Region {}
          WlrLayershell.namespace: "ghost-ready"
          WlrLayershell.layer: WlrLayer.Overlay
          WlrLayershell.keyboardFocus: WlrKeyboardFocus.None

          // The ring's colours along this edge, sampled at fixed stops.
          readonly property int samples: 16
          readonly property int slices: 12
          property var stops: []
          readonly property var stopPositions: {
            var positions = []
            for (var i = 0; i < edgeWindow.samples; i++) {
              positions.push(root.ringAt(edgeWindow.edge, i / (edgeWindow.samples - 1) * edgeWindow.length, edgeWindow.across, edgeWindow.down))
            }
            return positions
          }

          Component {
            id: stop
            GradientStop {}
          }

          Component.onCompleted: {
            var made = []
            for (var i = 0; i < edgeWindow.samples; i++) made.push(stop.createObject(colours, { position: i / (edgeWindow.samples - 1) }))
            edgeWindow.stops = made
            colours.stops = made
            edgeWindow.paint()
          }

          function paint() {
            if (!edgeWindow.visible || edgeWindow.stops.length === 0 || edgeWindow.perimeter <= 0) return
            var positions = edgeWindow.stopPositions
            for (var i = 0; i < edgeWindow.stops.length; i++) {
              edgeWindow.stops[i].color = root.glowAt(positions[i], edgeWindow.perimeter, edgeWindow.from)
            }
          }

          Connections {
            target: root
            // `phase` advances on every frame while `root.lit` is true, carrying `front` and `flare` with it.
            function onPhaseChanged() { edgeWindow.paint() }
          }
          onVisibleChanged: edgeWindow.paint()

          // The ring's colours along this edge. It is drawn in slices that
          // dim away from the screen's edge, since a shader's mask is not to
          // be had on every renderer: strongest at the edge, gone by
          // `reach` of the way in.
          Gradient {
            id: colours
            orientation: edgeWindow.horizontal ? Gradient.Horizontal : Gradient.Vertical
          }

          function dimAt(depth) {
            if (edgeWindow.reach <= 0) return 0
            var x = depth / edgeWindow.reach
            if (x >= 1) return 0
            if (x < 0.3) return 0.85 - (0.85 - 0.38) * (x / 0.3)
            if (x < 0.65) return 0.38 - (0.38 - 0.1) * ((x - 0.3) / 0.35)
            return 0.1 * (1 - (x - 0.65) / 0.35)
          }

          Repeater {
            model: edgeWindow.slices
            Rectangle {
              required property int index
              // 0 at the screen's edge, 1 at the surface's inner side.
              readonly property real depth: (index + 0.5) / edgeWindow.slices
              readonly property real thick: (edgeWindow.horizontal ? edgeWindow.height : edgeWindow.width) / edgeWindow.slices
              readonly property real along: edgeWindow.fromStart ? index * thick : (edgeWindow.slices - 1 - index) * thick
              x: edgeWindow.horizontal ? 0 : along
              y: edgeWindow.horizontal ? along : 0
              width: edgeWindow.horizontal ? edgeWindow.width : Math.ceil(thick)
              height: edgeWindow.horizontal ? Math.ceil(thick) : edgeWindow.height
              opacity: edgeWindow.dimAt(depth)
              gradient: colours
            }
          }
        }
      }
    }
  }
}
