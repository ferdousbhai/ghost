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
  readonly property var listedDecisions: widget.decisionModelsOf(widget.decisionShowing)
  property bool picking: false
  property bool addingProvider: false
  property bool pickingDecision: false
  property bool addingDecisionProvider: false
  onPickingChanged: {
    if (picking) {
      pickingDecision = false
      card.widget.loadModels()
    } else {
      addingProvider = false
    }
  }
  onPickingDecisionChanged: {
    if (pickingDecision) {
      picking = false
      card.widget.loadDecisionModels()
    } else {
      addingDecisionProvider = false
    }
  }
  Connections {
    target: card.widget
    function onPopupOpenChanged() {
      if (!card.widget.popupOpen) {
        card.picking = false
        card.addingProvider = false
        card.pickingDecision = false
        card.addingDecisionProvider = false
      }
    }
  }
  readonly property int rows: 7
  readonly property real rowHeight: Style.font.body + Style.space(18)
  function listHeight(count, spacing) {
    return Math.min(count, card.rows) * (card.rowHeight + spacing) - (count > 0 ? spacing : 0)
  }

  spacing: Style.space(12)

  function actionLabel(name) {
    if (name === "archive") return card.words.t("action.archive")
    if (name === "spam") return card.words.t("action.spam")
    if (name === "trash") return card.words.t("action.trash")
    if (name === "block") return card.words.t("action.block")
    return ""
  }

  component Plain: Text {
    textFormat: Text.PlainText
    color: card.ink
    font.family: Style.font.family
    font.pixelSize: Style.font.body
    elide: Text.ElideRight
    maximumLineCount: 1
  }

  // One curated For you row: optional reminder checkbox on the left, clickable body (opens in app/browser/editor
  // or asks Ghost), plus inline Ask Ghost and Dismiss buttons on the right.
  component ForYouRow: Item {
    id: fyRow
    required property var item
    property bool urgent: false
    readonly property string metaText: {
      var parts = []
      if (item.source !== "") parts.push(item.source)
      if (item.from !== "") parts.push(item.from)
      if (item.due !== "") parts.push(item.due)
      return parts.join(" · ")
    }

    width: card.width
    height: fyBody.implicitHeight + Style.space(10)

    Rectangle {
      anchors.fill: parent
      radius: Style.cornerRadius
      color: fyBodyMouse.containsMouse || fyTickMouse.containsMouse ? Style.hoverFill : "transparent"
    }
    Column {
      id: fyBody
      anchors.left: parent.left
      anchors.leftMargin: fyTick.visible ? fyTick.width + Style.space(14) : Style.space(4)
      anchors.right: fyActions.left
      anchors.rightMargin: Style.space(8)
      anchors.verticalCenter: parent.verticalCenter
      spacing: Style.space(2)

      Plain {
        width: parent.width
        text: fyRow.item.title
        font.bold: fyRow.urgent
        opacity: fyRow.urgent ? 1 : 0.9
      }
      Plain {
        visible: fyRow.metaText !== ""
        width: parent.width
        text: fyRow.metaText
        font.pixelSize: Style.font.caption
        opacity: card.faint
      }
    }
    MouseArea {
      id: fyBodyMouse
      anchors.left: parent.left
      anchors.right: fyActions.left
      anchors.top: parent.top
      anchors.bottom: parent.bottom
      hoverEnabled: true
      cursorShape: Qt.PointingHandCursor
      onClicked: {
        if (fyRow.item.canOpen) card.widget.openForYou(fyRow.item.id)
        else card.widget.askForYou(fyRow.item.id)
      }
    }
    // Reminder checkbox, drawn over the row's left edge so a click completes the item in place.
    Rectangle {
      id: fyTick
      visible: fyRow.item.canTick
      anchors.left: parent.left
      anchors.leftMargin: Style.space(4)
      anchors.verticalCenter: parent.verticalCenter
      width: Style.font.body + Style.space(2)
      height: width
      radius: Math.min(Style.cornerRadius, Style.space(4))
      color: fyTickMouse.containsMouse ? Style.hoverFill : "transparent"
      border.width: Math.max(1, Style.space(1))
      border.color: Qt.rgba(card.ink.r, card.ink.g, card.ink.b, fyTickMouse.containsMouse ? 1 : card.faint)

      MouseArea {
        id: fyTickMouse
        anchors.fill: parent
        anchors.margins: -Style.space(4)
        hoverEnabled: true
        cursorShape: Qt.PointingHandCursor
        onClicked: card.widget.completeForYou(fyRow.item.id)
      }
    }
    Row {
      id: fyActions
      anchors.right: parent.right
      anchors.rightMargin: Style.space(4)
      anchors.verticalCenter: parent.verticalCenter
      spacing: Style.space(8)

      Rectangle {
        visible: fyRow.item.recommendedAction !== ""
        height: fyActLabel.implicitHeight + Style.space(4)
        width: fyActLabel.implicitWidth + Style.space(10)
        anchors.verticalCenter: parent.verticalCenter
        radius: Style.cornerRadius
        color: fyActMouse.containsMouse ? Style.hoverFill : "transparent"
        border.width: 1
        border.color: Qt.alpha(card.ink, fyActMouse.containsMouse ? 0.6 : 0.25)

        Plain {
          id: fyActLabel
          anchors.centerIn: parent
          text: card.actionLabel(fyRow.item.recommendedAction)
          font.pixelSize: Style.font.caption
          opacity: fyActMouse.containsMouse ? 1 : 0.85
        }
        MouseArea {
          id: fyActMouse
          anchors.fill: parent
          hoverEnabled: true
          cursorShape: Qt.PointingHandCursor
          onClicked: card.widget.actForYou(fyRow.item.id, fyRow.item.recommendedAction)
        }
      }
      Plain {
        text: "󰊠"
        font.pixelSize: Style.font.body
        opacity: fyAskMouse.containsMouse ? 1 : card.faint
        MouseArea {
          id: fyAskMouse
          anchors.fill: parent
          anchors.margins: -Style.space(4)
          hoverEnabled: true
          cursorShape: Qt.PointingHandCursor
          onClicked: card.widget.askForYou(fyRow.item.id)
        }
      }
      Plain {
        text: "×"
        font.pixelSize: Style.font.body
        opacity: fyCloseMouse.containsMouse ? 1 : card.faint
        MouseArea {
          id: fyCloseMouse
          anchors.fill: parent
          anchors.margins: -Style.space(4)
          hoverEnabled: true
          cursorShape: Qt.PointingHandCursor
          onClicked: card.widget.dismissForYou(fyRow.item.id)
        }
      }
    }
  }

  component SectionHeader: Column {
    property string title: ""
    width: parent.width
    spacing: Style.space(6)
    PanelSeparator { foreground: card.ink }
    Item { width: 1; height: Style.space(2) }
    PanelSectionHeader {
      visible: title !== ""
      width: parent.width
      text: title
      foreground: card.ink
    }
  }

  component ProviderLoginPicker: Column {
    property bool active: false
    signal picked(string provider)
    visible: active
    width: parent.width
    spacing: Style.space(4)

    ListView {
      id: providerLoginList
      visible: card.widget.allProviders.length > 0
      width: parent.width
      height: card.listHeight(count, spacing)
      spacing: Style.space(4)
      clip: true
      boundsBehavior: Flickable.StopAtBounds
      model: card.widget.allProviders

      delegate: Rectangle {
        id: providerLoginRow
        required property var modelData

        width: providerLoginList.width
        height: card.rowHeight
        radius: Style.cornerRadius
        color: providerLoginMouse.containsMouse ? Style.hoverFill : "transparent"
        border.width: 1
        border.color: Qt.alpha(card.ink, providerLoginRow.modelData.signedIn ? 0.4 : 0.18)

        Plain {
          anchors.left: parent.left
          anchors.right: providerLoginMark.visible ? providerLoginMark.left : parent.right
          anchors.leftMargin: Style.spacing.controlPaddingX
          anchors.rightMargin: Style.spacing.controlPaddingX
          anchors.verticalCenter: parent.verticalCenter
          text: providerLoginRow.modelData.provider
        }
        Plain {
          id: providerLoginMark
          visible: providerLoginRow.modelData.signedIn
          anchors.right: parent.right
          anchors.rightMargin: Style.spacing.controlPaddingX
          anchors.verticalCenter: parent.verticalCenter
          text: card.words.t("card.provider.signedin")
          font.pixelSize: Style.font.bodySmall
          opacity: card.faint
        }
        MouseArea {
          id: providerLoginMouse
          anchors.fill: parent
          hoverEnabled: true
          cursorShape: Qt.PointingHandCursor
          onClicked: picked(providerLoginRow.modelData.provider)
        }
      }
    }
    Plain {
      visible: card.widget.allProviders.length === 0
      width: parent.width
      text: card.words.t(card.widget.loadingProviders ? "reach.checking" : "card.provider.none")
      font.pixelSize: Style.font.bodySmall
      opacity: card.faint
    }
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

    SectionHeader { title: card.words.t("card.question") }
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

    SectionHeader { title: card.words.t("card.working") }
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

    SectionHeader {}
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

  // Consolidated decision-filtered For you hub: grouped into Needs you and FYI & Workers,
  // with direct Open, Reminder checkboxes, 1-click configured actions, Ask Ghost, Refresh, Dismiss, and Undo ledger.
  Column {
    visible: card.widget.forYouCount > 0 || card.widget.forYouItems.length > 0 || card.widget.forYouActions.length > 0
    width: parent.width
    spacing: Style.space(6)

    PanelSeparator { foreground: card.ink }
    Item {
      width: parent.width
      height: forYouTitle.implicitHeight + Style.space(4)

      PanelSectionHeader {
        id: forYouTitle
        anchors.left: parent.left
        anchors.verticalCenter: parent.verticalCenter
        width: parent.width - forYouRefresh.width - Style.space(8)
        text: card.words.tn("card.foryou", card.widget.forYouCount).arg(Commons.I18n.formatNumber(card.widget.forYouCount))
        foreground: card.ink
        elide: Text.ElideRight
      }
      Plain {
        id: forYouRefresh
        anchors.right: parent.right
        anchors.verticalCenter: parent.verticalCenter
        text: card.widget.forYouRefreshing ? "…" : card.words.t("card.foryou.refresh")
        font.pixelSize: Style.font.caption
        opacity: forYouRefreshMouse.containsMouse ? 1 : card.faint
        MouseArea {
          id: forYouRefreshMouse
          anchors.fill: parent
          anchors.margins: -Style.space(4)
          hoverEnabled: true
          cursorShape: Qt.PointingHandCursor
          onClicked: card.widget.refreshForYou()
        }
      }
    }
    Column {
      visible: card.widget.forYouNeeds.length > 0
      width: parent.width
      spacing: Style.space(2)

      Plain {
        visible: card.widget.forYouRest.length > 0
        width: parent.width
        text: card.words.t("card.foryou.needs")
        font.pixelSize: Style.font.caption
        opacity: card.faint
      }
      Repeater {
        model: card.widget.forYouNeeds
        delegate: ForYouRow {
          required property var modelData
          item: modelData
          urgent: true
        }
      }
    }
    Column {
      visible: card.widget.forYouRest.length > 0
      width: parent.width
      spacing: Style.space(2)

      Plain {
        visible: card.widget.forYouNeeds.length > 0
        width: parent.width
        text: card.words.t("card.foryou.fyi")
        font.pixelSize: Style.font.caption
        opacity: card.faint
      }
      Repeater {
        model: card.widget.forYouRest
        delegate: ForYouRow {
          required property var modelData
          item: modelData
          urgent: false
        }
      }
    }
    Plain {
      visible: card.widget.forYouMore > 0
      width: parent.width
      text: card.words.tn("card.foryou.more", card.widget.forYouMore).arg(card.widget.forYouMore)
      font.pixelSize: Style.font.bodySmall
      opacity: card.faint
    }
    // Collapsible Handled by Ghost drawer: recent auto-executed and shadow-mode (dryRun) actions with Apply/Undo.
    Column {
      visible: card.widget.forYouActions.length > 0
      width: parent.width
      spacing: Style.space(4)

      Rectangle {
        width: parent.width
        height: handledHeader.implicitHeight + Style.space(8)
        radius: Style.cornerRadius
        color: handledMouse.containsMouse ? Style.hoverFill : "transparent"

        Plain {
          id: handledHeader
          anchors.left: parent.left
          anchors.right: handledArrow.left
          anchors.verticalCenter: parent.verticalCenter
          text: card.words.tn("card.foryou.handled", card.widget.forYouActions.length).arg(Commons.I18n.formatNumber(card.widget.forYouActions.length))
          font.pixelSize: Style.font.bodySmall
          opacity: card.faint
        }
        Plain {
          id: handledArrow
          anchors.right: parent.right
          anchors.verticalCenter: parent.verticalCenter
          text: card.widget.forYouActionsOpen ? "▴" : "▾"
          font.pixelSize: Style.font.caption
          opacity: card.faint
        }
        MouseArea {
          id: handledMouse
          anchors.fill: parent
          hoverEnabled: true
          cursorShape: Qt.PointingHandCursor
          onClicked: card.widget.forYouActionsOpen = !card.widget.forYouActionsOpen
        }
      }
      Repeater {
        model: card.widget.forYouActionsOpen ? card.widget.forYouActions : []

        delegate: Item {
          id: actRow
          required property var modelData
          width: card.width
          height: actTextCol.implicitHeight + Style.space(6)

          Column {
            id: actTextCol
            anchors.left: parent.left
            anchors.right: actBtns.left
            anchors.rightMargin: Style.space(8)
            anchors.verticalCenter: parent.verticalCenter
            spacing: Style.space(1)

            Plain {
              width: parent.width
              text: actRow.modelData.title
              font.pixelSize: Style.font.bodySmall
              opacity: actRow.modelData.undone ? 0.45 : 0.9
            }
            Plain {
              width: parent.width
              text: actRow.modelData.undone
                ? card.words.t("card.foryou.undone").arg(actRow.modelData.source)
                : actRow.modelData.dryRun
                  ? card.words.t("card.foryou.would").arg(actRow.modelData.action).arg(actRow.modelData.source).arg(actRow.modelData.confidence)
                  : card.words.t("card.foryou.acted").arg(card.actionLabel(actRow.modelData.action)).arg(actRow.modelData.source).arg(actRow.modelData.confidence)
              font.pixelSize: Style.font.caption
              opacity: card.faint
            }
          }
          Row {
            id: actBtns
            anchors.right: parent.right
            anchors.verticalCenter: parent.verticalCenter
            spacing: Style.space(6)

            Plain {
              visible: actRow.modelData.dryRun && !actRow.modelData.undone
              text: card.words.t("card.foryou.apply")
              font.pixelSize: Style.font.caption
              font.bold: true
              opacity: applyMouse.containsMouse ? 1 : 0.85
              MouseArea {
                id: applyMouse
                anchors.fill: parent
                anchors.margins: -Style.space(4)
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onClicked: card.widget.actForYou(actRow.modelData.itemId, actRow.modelData.action)
              }
            }
            Plain {
              visible: actRow.modelData.dryRun && !actRow.modelData.undone
              text: card.words.t("card.foryou.keep")
              font.pixelSize: Style.font.caption
              opacity: keepMouse.containsMouse ? 1 : card.faint
              MouseArea {
                id: keepMouse
                anchors.fill: parent
                anchors.margins: -Style.space(4)
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onClicked: card.widget.undoForYou(actRow.modelData.id)
              }
            }
            Plain {
              visible: !actRow.modelData.dryRun && actRow.modelData.canUndo && !actRow.modelData.undone
              text: card.words.t("card.foryou.undo")
              font.pixelSize: Style.font.caption
              opacity: undoMouse.containsMouse ? 1 : card.faint
              MouseArea {
                id: undoMouse
                anchors.fill: parent
                anchors.margins: -Style.space(4)
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onClicked: card.widget.undoForYou(actRow.modelData.id)
              }
            }
          }
        }
      }
    }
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

  // What answers, and the choice of it: always shown while ghostd runs. Opens on Local, signed-in providers
  // (with their models and sign-out), and "+ Add provider" to sign in via a floating terminal.
  Column {
    visible: card.widget.state_ !== "away"
    width: parent.width
    spacing: Style.space(6)

    SectionHeader { title: card.words.t("card.model") }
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
        // The model in use: the cloud model named, else the local model by name, else none.
        text: card.widget.chosen !== "" ? card.widget.chosen
          : card.widget.answering !== "" ? card.widget.answering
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
      height: card.listHeight(count, spacing)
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
    // Every provider Ghost knows: clicking one opens a floating terminal to sign in.
    ProviderLoginPicker {
      active: card.picking && card.addingProvider
      onPicked: function(provider) {
        card.widget.loginProvider(provider)
        card.picking = false
        card.addingProvider = false
      }
    }
  }

  // The decision model (`ghost decide`): local (llama.cpp / Omarchy) or a cloud classifier such as
  // google/gemini-decision-1, chosen independently from the main LLM.
  Column {
    visible: card.widget.state_ !== "away"
    width: parent.width
    spacing: Style.space(6)

    SectionHeader { title: card.words.t("card.decision") }
    Rectangle {
      id: currentDecision
      width: parent.width
      height: currentDecisionName.implicitHeight + Style.space(10)
      radius: Style.cornerRadius
      color: currentDecisionMouse.containsMouse ? Style.hoverFill : "transparent"
      border.width: 1
      border.color: Qt.alpha(card.ink, card.pickingDecision ? 0.6 : 0.18)

      Plain {
        id: currentDecisionName
        anchors.left: parent.left
        anchors.right: decisionArrow.left
        anchors.leftMargin: Style.spacing.controlPaddingX
        anchors.verticalCenter: parent.verticalCenter
        text: card.widget.decisionChosen !== "" ? card.widget.decisionChosen
          : card.widget.decisionAnswering !== "" ? card.widget.decisionAnswering
          : card.words.t("decision.none")
      }
      Plain {
        id: decisionArrow
        anchors.right: parent.right
        anchors.rightMargin: Style.spacing.controlPaddingX
        anchors.verticalCenter: parent.verticalCenter
        text: card.pickingDecision ? "▴" : "▾"
        opacity: card.faint
      }
      MouseArea {
        id: currentDecisionMouse
        anchors.fill: parent
        hoverEnabled: true
        cursorShape: Qt.PointingHandCursor
        onClicked: card.pickingDecision = !card.pickingDecision
      }
    }
    Flow {
      visible: card.pickingDecision
      width: parent.width
      spacing: Style.space(6)

      Button {
        text: card.words.t("card.model.local")
        bordered: true
        foreground: card.ink
        opacity: card.widget.decisionIsLocal && card.widget.decisionChosen === "" && !card.addingDecisionProvider ? 1 : card.faint
        onClicked: { card.widget.chooseDecisionLocal(); card.pickingDecision = false }
      }
      Repeater {
        model: card.widget.decisionProviders

        delegate: Button {
          required property string modelData
          text: modelData
          bordered: true
          foreground: card.ink
          opacity: !card.addingDecisionProvider && modelData === card.widget.decisionShowing ? 1 : card.faint
          onClicked: { card.widget.decisionProvider = modelData; card.addingDecisionProvider = false }
        }
      }
      Button {
        text: card.words.t("card.provider.add")
        bordered: true
        foreground: card.ink
        opacity: card.addingDecisionProvider ? 1 : card.faint
        onClicked: {
          card.addingDecisionProvider = !card.addingDecisionProvider
          if (card.addingDecisionProvider && card.widget.allProviders.length === 0) card.widget.loadProviders()
        }
      }
    }
    ListView {
      id: decisionList
      visible: card.pickingDecision && !card.addingDecisionProvider && card.listedDecisions.length > 0
      width: parent.width
      height: card.listHeight(count, spacing)
      spacing: Style.space(4)
      clip: true
      boundsBehavior: Flickable.StopAtBounds
      model: card.listedDecisions

      delegate: Rectangle {
        id: decisionRow
        required property string modelData
        readonly property bool inUse: card.widget.decisionChosen === card.widget.decisionShowing + "/" + modelData

        width: decisionList.width
        height: card.rowHeight
        radius: Style.cornerRadius
        color: decisionRowMouse.containsMouse ? Style.hoverFill : "transparent"
        border.width: 1
        border.color: Qt.alpha(card.ink, decisionRow.inUse ? 0.6 : 0.18)

        Plain {
          anchors.left: parent.left
          anchors.right: parent.right
          anchors.leftMargin: Style.spacing.controlPaddingX
          anchors.rightMargin: Style.spacing.controlPaddingX
          anchors.verticalCenter: parent.verticalCenter
          text: decisionRow.modelData
          font.bold: decisionRow.inUse
        }
        MouseArea {
          id: decisionRowMouse
          anchors.fill: parent
          hoverEnabled: true
          cursorShape: Qt.PointingHandCursor
          onClicked: { card.widget.chooseDecision(card.widget.decisionShowing, decisionRow.modelData); card.pickingDecision = false }
        }
      }
    }
    Button {
      visible: card.pickingDecision && !card.addingDecisionProvider && card.widget.decisionShowing !== "" && card.widget.decisionShowing !== "llama.cpp"
      text: card.words.t("card.signout").arg(card.widget.decisionShowing)
      bordered: true
      foreground: card.ink
      opacity: card.faint
      onClicked: card.widget.logoutProvider(card.widget.decisionShowing)
    }
    ProviderLoginPicker {
      active: card.pickingDecision && card.addingDecisionProvider
      onPicked: function(provider) {
        card.widget.loginProvider(provider)
        card.pickingDecision = false
        card.addingDecisionProvider = false
      }
    }
  }

  // Whether a phone can reach it. Where one can, a click on the line copies the phone's link.
  Column {
    visible: card.widget.state_ !== "away"
    width: parent.width
    spacing: Style.space(6)

    SectionHeader { title: card.words.t("card.reach") }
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
