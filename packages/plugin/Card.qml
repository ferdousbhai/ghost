// What drops from the bar on a right click on Ghost: who it is and what
// answers, then only what there is to say: its question with the answers to
// pick from, what it is doing with Stop, and whether a phone can reach it.
// Everything it shows it is handed by the widget (Widget.qml), which also
// runs what its buttons ask for.
//
// The question is the model's words. Every text here is Plain, which never reads its words as markup.
pragma ComponentBehavior: Bound
import QtQuick
import qs.Commons
import qs.Commons as Commons
import qs.Ui

Column {
  id: card

  // The widget: how the ghost stands, and summon, answer, stop, copyLink.
  required property var widget
  required property var words

  readonly property color ink: Commons.Color.popups.text
  readonly property real faint: 0.6
  // The models of the provider picked, whether the list of them is open, and how many rows of it show at once.
  readonly property var listed: widget.modelsOf(widget.showing)
  property bool picking: false
  property bool addingProvider: false
  onPickingChanged: if (!picking) addingProvider = false
  readonly property int rows: 7
  readonly property real rowHeight: Style.font.body + Style.space(18)

  spacing: Style.space(12)

  component Plain: Text {
    textFormat: Text.PlainText
    color: card.ink
    font.family: Style.font.family
    font.pixelSize: Style.font.body
    elide: Text.ElideRight
    maximumLineCount: 1
  }

  PanelHero {
    width: parent.width
    title: "Ghost"
    meta: card.widget.state_ === "away" ? card.words.t("card.away") : card.widget.answers
    foreground: card.ink
    iconOpacity: card.widget.state_ === "away" ? 0.5 : 1
    iconComponent: Component {
      Plain {
        text: card.widget.state_ === "away" ? "󰧵" : card.widget.state_ === "working" ? "󱙝" : "󰊠"
        font.pixelSize: Style.font.display
        // The bar's own sign that something wants a look.
        color: card.widget.state_ === "asking" ? Commons.Color.urgent : card.ink
      }
    }
  }

  // Its question, and the answers it offers: a click gives one.
  Column {
    visible: card.widget.questionText !== ""
    width: parent.width
    spacing: Style.space(6)

    PanelSeparator { foreground: card.ink }
    Item { width: 1; height: Style.space(2) }
    PanelSectionHeader {
      width: parent.width
      text: card.words.t("card.question")
      foreground: card.ink
    }
    Plain {
      width: parent.width
      text: card.widget.questionText
      wrapMode: Text.WordWrap
      maximumLineCount: 8
    }
    Repeater {
      model: card.widget.options

      delegate: Rectangle {
        id: option
        required property var modelData
        required property int index

        width: card.width
        height: label.implicitHeight + (meaning.visible ? meaning.implicitHeight : 0) + Style.space(10)
        radius: Style.cornerRadius
        color: optionMouse.containsMouse ? Style.hoverFill : "transparent"
        border.width: 1
        border.color: Qt.alpha(card.ink, 0.18)

        Column {
          anchors.left: parent.left
          anchors.right: parent.right
          anchors.leftMargin: Style.spacing.controlPaddingX
          anchors.rightMargin: Style.spacing.controlPaddingX
          anchors.verticalCenter: parent.verticalCenter

          Plain {
            id: label
            width: parent.width
            text: option.modelData.label
            // The ghost lists the answer it recommends first.
            font.bold: option.index === 0
          }
          Plain {
            id: meaning
            visible: option.modelData.description !== ""
            width: parent.width
            text: option.modelData.description
            font.pixelSize: Style.font.bodySmall
            opacity: card.faint
          }
        }
        MouseArea {
          id: optionMouse
          anchors.fill: parent
          hoverEnabled: true
          cursorShape: Qt.PointingHandCursor
          onClicked: card.widget.answer(option.modelData.label)
        }
      }
    }
    Button {
      text: card.words.t("card.type")
      bordered: true
      foreground: card.ink
      onClicked: card.widget.summon()
    }
  }

  // The turn that is running: the command it is on, and Stop.
  Column {
    visible: card.widget.running
    width: parent.width
    spacing: Style.space(6)

    PanelSeparator { foreground: card.ink }
    Item { width: 1; height: Style.space(2) }
    PanelSectionHeader {
      width: parent.width
      text: card.words.t("card.working")
      foreground: card.ink
    }
    Plain {
      width: parent.width
      text: card.widget.doing !== "" ? card.widget.doing : card.words.t("doing.thinking")
      font.family: card.widget.doing !== "" ? Style.font.monoFamily || Style.font.family : Style.font.family
      opacity: card.widget.doing !== "" ? 1 : card.faint
    }
    Button {
      text: card.words.t("card.stop")
      bordered: true
      foreground: card.ink
      onClicked: card.widget.stop()
    }
  }

  // A newer ghostd is on disk: offer a restart once no turn is running.
  Column {
    visible: card.widget.restartNeeded
    width: parent.width
    spacing: Style.space(6)

    PanelSeparator { foreground: card.ink }
    Item { width: 1; height: Style.space(2) }
    Plain {
      width: parent.width
      text: card.words.t(card.widget.running ? "card.restart.busy" : "card.restart")
      wrapMode: Text.WordWrap
      maximumLineCount: 2
    }
    Button {
      visible: !card.widget.running
      text: card.words.t("card.restart.button")
      bordered: true
      foreground: card.ink
      onClicked: card.widget.restart()
    }
  }

  // The workers the ghost started, running on in the background: `ghost status` lists each.
  Plain {
    visible: card.widget.workers > 0
    width: parent.width
    text: card.words.tn("card.workers", card.widget.workers).arg(card.widget.workers)
    opacity: card.faint
    wrapMode: Text.WordWrap
  }

  // What arrived and waits: the ghost is handed it with your next message. A click on the line shows who each is
  // from and its first line, and another hides them.
  Column {
    visible: card.widget.waiting > 0
    width: parent.width
    spacing: Style.space(4)

    Rectangle {
      width: parent.width
      height: waitingLine.implicitHeight + Style.space(10)
      radius: Style.cornerRadius
      color: waitingMouse.containsMouse ? Style.hoverFill : "transparent"

      Plain {
        id: waitingLine
        anchors.left: parent.left
        anchors.right: parent.right
        anchors.verticalCenter: parent.verticalCenter
        text: card.words.tn("card.waiting", card.widget.waiting).arg(card.widget.waiting)
        opacity: card.faint
        wrapMode: Text.WordWrap
        maximumLineCount: 2
      }
      MouseArea {
        id: waitingMouse
        anchors.fill: parent
        hoverEnabled: true
        cursorShape: Qt.PointingHandCursor
        onClicked: card.widget.toggleArrived()
      }
    }
    Repeater {
      model: card.widget.arrivedOpen ? card.widget.arrived : []

      // Other people's words: Plain, as every text here is.
      delegate: Plain {
        required property var modelData
        width: card.width
        text: modelData.source + " · " + (modelData.from !== "" ? modelData.from + ": " : "") + modelData.line
        font.pixelSize: Style.font.bodySmall
        opacity: card.faint
        wrapMode: Text.WordWrap
        maximumLineCount: 2
      }
    }
    Plain {
      visible: card.widget.arrivedOpen && card.widget.arrivedMore > 0
      width: parent.width
      text: card.words.tn("card.waiting.more", card.widget.arrivedMore).arg(card.widget.arrivedMore)
      font.pixelSize: Style.font.bodySmall
      opacity: card.faint
    }
  }

  // What answers, and the choice of it: always shown while ghostd runs. Opens on Local, the providers pi is
  // signed in to (with their models and sign-out), and "+ Add provider" to sign in via a floating terminal.
  Column {
    visible: card.widget.state_ !== "away"
    width: parent.width
    spacing: Style.space(6)

    PanelSeparator { foreground: card.ink }
    Item { width: 1; height: Style.space(2) }
    PanelSectionHeader {
      width: parent.width
      text: card.words.t("card.model")
      foreground: card.ink
    }
    Rectangle {
      id: current
      width: parent.width
      height: currentName.implicitHeight + Style.space(10)
      radius: Style.cornerRadius
      color: currentMouse.containsMouse ? Style.hoverFill : "transparent"
      border.width: 1
      border.color: Qt.alpha(card.ink, card.picking ? 0.6 : 0.18)

      Plain {
        id: currentName
        anchors.left: parent.left
        anchors.right: arrow.left
        anchors.leftMargin: Style.spacing.controlPaddingX
        anchors.verticalCenter: parent.verticalCenter
        // The model in use: the one named, else pi's own or local by name, else none.
        text: card.widget.chosen !== "" ? card.widget.chosen
          : card.widget.answering !== "" ? card.widget.answering
          : card.widget.modelWhere === "cloud" ? card.words.t("card.model.own")
          : card.words.t("model.none")
      }
      Plain {
        id: arrow
        anchors.right: parent.right
        anchors.rightMargin: Style.spacing.controlPaddingX
        anchors.verticalCenter: parent.verticalCenter
        text: card.picking ? "▴" : "▾"
        opacity: card.faint
      }
      MouseArea {
        id: currentMouse
        anchors.fill: parent
        hoverEnabled: true
        cursorShape: Qt.PointingHandCursor
        onClicked: card.picking = !card.picking
      }
    }
    Flow {
      visible: card.picking
      width: parent.width
      spacing: Style.space(6)

      Button {
        text: card.words.t("card.model.local")
        bordered: true
        foreground: card.ink
        opacity: card.widget.isLocal && !card.addingProvider ? 1 : card.faint
        onClicked: { card.widget.chooseLocal(); card.picking = false }
      }
      Repeater {
        model: card.widget.providers

        delegate: Button {
          required property string modelData
          text: modelData
          bordered: true
          foreground: card.ink
          opacity: !card.addingProvider && modelData === card.widget.showing ? 1 : card.faint
          onClicked: { card.widget.provider = modelData; card.addingProvider = false }
        }
      }
      Button {
        text: card.words.t("card.provider.add")
        bordered: true
        foreground: card.ink
        opacity: card.addingProvider ? 1 : card.faint
        onClicked: {
          card.addingProvider = !card.addingProvider
          if (card.addingProvider && card.widget.allProviders.length === 0) card.widget.loadProviders()
        }
      }
    }
    // Every model of the provider, a few rows high: the list scrolls.
    ListView {
      id: list
      visible: card.picking && !card.addingProvider && card.listed.length > 0
      width: parent.width
      height: Math.min(count, card.rows) * (card.rowHeight + spacing) - (count > 0 ? spacing : 0)
      spacing: Style.space(4)
      clip: true
      boundsBehavior: Flickable.StopAtBounds
      model: card.listed

      delegate: Rectangle {
        id: row
        required property string modelData
        readonly property bool inUse: card.widget.chosen === card.widget.showing + "/" + modelData

        width: list.width
        height: card.rowHeight
        radius: Style.cornerRadius
        color: rowMouse.containsMouse ? Style.hoverFill : "transparent"
        border.width: 1
        border.color: Qt.alpha(card.ink, row.inUse ? 0.6 : 0.18)

        Plain {
          anchors.left: parent.left
          anchors.right: parent.right
          anchors.leftMargin: Style.spacing.controlPaddingX
          anchors.rightMargin: Style.spacing.controlPaddingX
          anchors.verticalCenter: parent.verticalCenter
          text: row.modelData
          font.bold: row.inUse
        }
        MouseArea {
          id: rowMouse
          anchors.fill: parent
          hoverEnabled: true
          cursorShape: Qt.PointingHandCursor
          onClicked: { card.widget.choose(card.widget.showing, row.modelData); card.picking = false }
        }
      }
    }
    Button {
      visible: card.picking && !card.addingProvider && card.widget.showing !== ""
      text: card.words.t("card.signout").arg(card.widget.showing)
      bordered: true
      foreground: card.ink
      opacity: card.faint
      onClicked: card.widget.logoutProvider(card.widget.showing)
    }
    // Every provider pi knows: clicking one opens a floating terminal to sign in.
    ListView {
      id: providerList
      visible: card.picking && card.addingProvider && card.widget.allProviders.length > 0
      width: parent.width
      height: Math.min(count, card.rows) * (card.rowHeight + spacing) - (count > 0 ? spacing : 0)
      spacing: Style.space(4)
      clip: true
      boundsBehavior: Flickable.StopAtBounds
      model: card.widget.allProviders

      delegate: Rectangle {
        id: providerRow
        required property var modelData

        width: providerList.width
        height: card.rowHeight
        radius: Style.cornerRadius
        color: providerRowMouse.containsMouse ? Style.hoverFill : "transparent"
        border.width: 1
        border.color: Qt.alpha(card.ink, providerRow.modelData.signedIn ? 0.4 : 0.18)

        Plain {
          anchors.left: parent.left
          anchors.right: providerMark.visible ? providerMark.left : parent.right
          anchors.leftMargin: Style.spacing.controlPaddingX
          anchors.rightMargin: Style.spacing.controlPaddingX
          anchors.verticalCenter: parent.verticalCenter
          text: providerRow.modelData.provider
        }
        Plain {
          id: providerMark
          visible: providerRow.modelData.signedIn
          anchors.right: parent.right
          anchors.rightMargin: Style.spacing.controlPaddingX
          anchors.verticalCenter: parent.verticalCenter
          text: card.words.t("card.provider.signedin")
          font.pixelSize: Style.font.bodySmall
          opacity: card.faint
        }
        MouseArea {
          id: providerRowMouse
          anchors.fill: parent
          hoverEnabled: true
          cursorShape: Qt.PointingHandCursor
          onClicked: {
            card.widget.loginProvider(providerRow.modelData.provider)
            card.picking = false
            card.addingProvider = false
          }
        }
      }
    }
    Plain {
      visible: card.picking && card.addingProvider && card.widget.allProviders.length === 0
      width: parent.width
      text: card.words.t(card.widget.loadingProviders ? "reach.checking" : "card.provider.none")
      font.pixelSize: Style.font.bodySmall
      opacity: card.faint
    }
  }

  // Whether a phone can reach it. Where one can, a click on the line copies the phone's link.
  Column {
    visible: card.widget.state_ !== "away"
    width: parent.width
    spacing: Style.space(6)

    PanelSeparator { foreground: card.ink }
    Item { width: 1; height: Style.space(2) }
    PanelSectionHeader {
      width: parent.width
      text: card.words.t("card.reach")
      foreground: card.ink
    }
    Rectangle {
      id: reachRow
      readonly property bool copies: !!card.widget.reach && card.widget.reach.on && card.widget.reach.link !== ""
      property bool copied: false

      width: parent.width
      height: reachLine.implicitHeight + Style.space(10)
      radius: Style.cornerRadius
      color: reachRow.copies && reachMouse.containsMouse ? Style.hoverFill : "transparent"

      Plain {
        id: reachLine
        anchors.left: parent.left
        anchors.right: parent.right
        anchors.verticalCenter: parent.verticalCenter
        text: !card.widget.reach ? card.words.t("reach.checking")
          : reachRow.copied ? card.words.t("reach.copied")
          : card.widget.reach.on ? card.words.t("reach.on").arg(card.widget.reach.host)
          : card.words.t("reach.off")
        opacity: card.widget.reach && card.widget.reach.on ? 1 : card.faint
        wrapMode: Text.WordWrap
        maximumLineCount: 2
      }
      MouseArea {
        id: reachMouse
        anchors.fill: parent
        enabled: reachRow.copies
        hoverEnabled: true
        cursorShape: Qt.PointingHandCursor
        onClicked: { card.widget.copyLink(); reachRow.copied = true; copiedFor.restart() }
      }
      // It says that it copied, for a moment.
      Timer { id: copiedFor; interval: 1600; onTriggered: reachRow.copied = false }
    }
  }
}
