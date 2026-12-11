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
  // The decision models of the provider picked, whether each list is open, and how many rows show at once.
  readonly property var listedDecisions: widget.decisionModelsOf(widget.decisionShowing)
  property bool picking: false
  property bool pickingDecision: false
  onPickingChanged: {
    if (picking) {
      pickingDecision = false
      card.widget.loadModels()
    }
  }
  onPickingDecisionChanged: {
    if (pickingDecision) {
      picking = false
      card.widget.loadDecisionModels()
    }
  }
  Connections {
    target: card.widget
    function onPopupOpenChanged() {
      if (!card.widget.popupOpen) {
        card.picking = false
        card.pickingDecision = false
      }
    }
  }
  readonly property int rows: 7
  readonly property real rowHeight: Style.font.bodySmall + Style.space(10)
  function listHeight(count, spacing) {
    return Math.min(count, card.rows) * (card.rowHeight + spacing) - (count > 0 ? spacing : 0)
  }

  spacing: Style.space(6)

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

  // Compact inline bordered action button used across banners, For you rows, and picker chips.
  component PillButton: Rectangle {
    id: pill
    required property string text
    property bool active: false
    property bool strong: false
    signal clicked()

    implicitWidth: pillLabel.implicitWidth + Style.space(12)
    implicitHeight: pillLabel.implicitHeight + Style.space(6)
    radius: Style.cornerRadius
    color: pillMouse.containsMouse ? Style.hoverFill : "transparent"
    border.width: 1
    border.color: Qt.alpha(card.ink, pill.active || pillMouse.containsMouse ? 0.6 : 0.25)

    Plain {
      id: pillLabel
      anchors.centerIn: parent
      text: pill.text
      font.pixelSize: Style.font.caption
      font.bold: pill.strong
      opacity: pill.active || pillMouse.containsMouse ? 1 : 0.85
    }
    MouseArea {
      id: pillMouse
      anchors.fill: parent
      hoverEnabled: true
      cursorShape: Qt.PointingHandCursor
      onClicked: pill.clicked()
    }
  }

  // One curated For you row: optional reminder checkbox on the left, clickable body (opens in app/browser/editor
  // or asks Ghost), 1-click recommended action pill, and hover-revealed Ask Ghost + Dismiss icons on the right.
  component ForYouRow: Item {
    id: fyRow
    required property var item
    property bool urgent: false
    readonly property var entry: item && typeof item === "object" ? item : ({})
    readonly property string metaText: {
      var parts = []
      if (entry.source) parts.push(entry.source)
      if (entry.from) parts.push(entry.from)
      if (entry.due) parts.push(entry.due)
      return parts.join(" · ")
    }

    width: card.width
    height: fyBody.implicitHeight + Style.space(6)

    HoverHandler { id: fyHover }

    Rectangle {
      anchors.fill: parent
      radius: Style.cornerRadius
      color: fyHover.hovered ? Style.hoverFill : "transparent"
    }
    Column {
      id: fyBody
      anchors.left: parent.left
      anchors.leftMargin: fyTick.visible ? fyTick.width + Style.space(10) : Style.space(4)
      anchors.right: fyActions.width > 0 ? fyActions.left : parent.right
      anchors.rightMargin: fyActions.width > 0 ? Style.space(6) : Style.space(4)
      anchors.verticalCenter: parent.verticalCenter
      spacing: Style.space(1)

      Plain {
        width: parent.width
        text: fyRow.entry.title || ""
        font.pixelSize: Style.font.bodySmall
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
      cursorShape: Qt.PointingHandCursor
      onClicked: {
        if (!fyRow.entry.id) return
        if (fyRow.entry.canOpen) card.widget.openForYou(fyRow.entry.id)
        else card.widget.askForYou(fyRow.entry.id)
      }
    }
    // Reminder checkbox, drawn over the row's left edge so a click completes the item in place.
    Rectangle {
      id: fyTick
      visible: fyRow.entry.canTick === true
      anchors.left: parent.left
      anchors.leftMargin: Style.space(4)
      anchors.verticalCenter: parent.verticalCenter
      width: Style.font.bodySmall + Style.space(2)
      height: width
      radius: Math.min(Style.cornerRadius, Style.space(3))
      color: fyTickMouse.containsMouse ? Style.hoverFill : "transparent"
      border.width: Math.max(1, Style.space(1))
      border.color: Qt.rgba(card.ink.r, card.ink.g, card.ink.b, fyTickMouse.containsMouse ? 1 : card.faint)

      MouseArea {
        id: fyTickMouse
        anchors.fill: parent
        anchors.margins: -Style.space(4)
        hoverEnabled: true
        cursorShape: Qt.PointingHandCursor
        onClicked: if (fyRow.entry.id) card.widget.completeForYou(fyRow.entry.id)
      }
    }
    Row {
      id: fyActions
      anchors.right: parent.right
      anchors.rightMargin: Style.space(4)
      anchors.verticalCenter: parent.verticalCenter
      spacing: Style.space(6)

      PillButton {
        visible: !!fyRow.entry.recommendedAction
        anchors.verticalCenter: parent.verticalCenter
        text: card.actionLabel(fyRow.entry.recommendedAction || "")
        onClicked: if (fyRow.entry.id) card.widget.actForYou(fyRow.entry.id, fyRow.entry.recommendedAction)
      }
      Plain {
        visible: fyHover.hovered
        anchors.verticalCenter: parent.verticalCenter
        text: "󰊠"
        font.pixelSize: Style.font.bodySmall
        opacity: fyAskMouse.containsMouse ? 1 : card.faint
        MouseArea {
          id: fyAskMouse
          anchors.fill: parent
          anchors.margins: -Style.space(4)
          hoverEnabled: true
          cursorShape: Qt.PointingHandCursor
          onClicked: if (fyRow.entry.id) card.widget.askForYou(fyRow.entry.id)
        }
      }
      Plain {
        visible: fyHover.hovered
        anchors.verticalCenter: parent.verticalCenter
        text: "×"
        font.pixelSize: Style.font.bodySmall
        opacity: fyCloseMouse.containsMouse ? 1 : card.faint
        MouseArea {
          id: fyCloseMouse
          anchors.fill: parent
          anchors.margins: -Style.space(4)
          hoverEnabled: true
          cursorShape: Qt.PointingHandCursor
          onClicked: if (fyRow.entry.id) card.widget.dismissForYou(fyRow.entry.id)
        }
      }
    }
  }

  // One compact key-value row for the card's footer: faint label on the left, value + glyph on the right.
  component CompactRow: Rectangle {
    id: metaRow
    required property string label
    required property string value
    property string glyph: ""
    property bool interactive: true
    property bool active: false
    property bool dimValue: false
    property bool glyphStrong: false
    signal activated()

    width: parent ? parent.width : card.width
    height: Math.max(metaLabel.implicitHeight, metaValue.implicitHeight) + Style.space(8)
    radius: Style.cornerRadius
    color: (metaRow.interactive && metaMouse.containsMouse) || metaRow.active ? Style.hoverFill : "transparent"

    Plain {
      id: metaLabel
      anchors.left: parent.left
      anchors.leftMargin: Style.space(4)
      anchors.verticalCenter: parent.verticalCenter
      text: metaRow.label
      font.pixelSize: Style.font.bodySmall
      opacity: card.faint
    }
    Plain {
      id: metaValue
      anchors.left: metaLabel.right
      anchors.leftMargin: Style.space(12)
      anchors.right: metaGlyph.visible ? metaGlyph.left : parent.right
      anchors.rightMargin: metaGlyph.visible ? Style.space(6) : Style.space(4)
      anchors.verticalCenter: parent.verticalCenter
      horizontalAlignment: LayoutMirroring.enabled ? Text.AlignLeft : Text.AlignRight
      text: metaRow.value
      font.pixelSize: Style.font.bodySmall
      opacity: metaRow.dimValue ? card.faint : 1
    }
    Plain {
      id: metaGlyph
      visible: metaRow.glyph !== ""
      width: Math.max(implicitWidth, Style.font.bodySmall)
      horizontalAlignment: Text.AlignHCenter
      anchors.right: parent.right
      anchors.rightMargin: Style.space(4)
      anchors.verticalCenter: parent.verticalCenter
      text: metaRow.glyph
      font.pixelSize: Style.font.bodySmall
      opacity: metaRow.glyphStrong || (metaRow.interactive && metaMouse.containsMouse) || metaRow.active ? 1 : card.faint
    }
    MouseArea {
      id: metaMouse
      anchors.fill: parent
      enabled: metaRow.interactive
      hoverEnabled: true
      cursorShape: Qt.PointingHandCursor
      onClicked: metaRow.activated()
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

  // Its question, and the answers it offers: a click gives one, or jump straight to typing.
  Column {
    visible: card.widget.questionText !== ""
    width: parent.width
    spacing: Style.space(4)

    PanelSeparator { foreground: card.ink }
    Item {
      width: parent.width
      height: Math.max(questionTitle.implicitHeight, typeBtn.implicitHeight)

      PanelSectionHeader {
        id: questionTitle
        anchors.left: parent.left
        anchors.verticalCenter: parent.verticalCenter
        width: parent.width - typeBtn.width - Style.space(8)
        text: card.words.t("card.question")
        foreground: card.ink
        elide: Text.ElideRight
      }
      PillButton {
        id: typeBtn
        anchors.right: parent.right
        anchors.verticalCenter: parent.verticalCenter
        text: card.words.t("card.type")
        onClicked: card.widget.summon()
      }
    }
    Plain {
      width: parent.width
      text: card.widget.questionText
      font.pixelSize: Style.font.bodySmall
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
        height: label.implicitHeight + (meaning.visible ? meaning.implicitHeight : 0) + Style.space(8)
        radius: Style.cornerRadius
        color: optionMouse.containsMouse ? Style.hoverFill : "transparent"
        border.width: 1
        border.color: Qt.alpha(card.ink, optionMouse.containsMouse ? 0.45 : 0.18)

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
            font.pixelSize: Style.font.bodySmall
            // The ghost lists the answer it recommends first.
            font.bold: option.index === 0
          }
          Plain {
            id: meaning
            visible: option.modelData.description !== ""
            width: parent.width
            text: option.modelData.description
            font.pixelSize: Style.font.caption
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
  }

  // Live status banners: running turn (inline Stop) and pending update (inline Restart) under one divider.
  Column {
    visible: card.widget.running || card.widget.restartNeeded
    width: parent.width
    spacing: Style.space(4)

    PanelSeparator { foreground: card.ink }
    Item {
      visible: card.widget.running
      width: parent.width
      height: Math.max(doingLine.implicitHeight, stopBtn.implicitHeight)

      Plain {
        id: doingLine
        anchors.left: parent.left
        anchors.right: stopBtn.left
        anchors.rightMargin: Style.space(8)
        anchors.verticalCenter: parent.verticalCenter
        text: card.widget.doing !== "" ? card.widget.doing : card.words.t("doing.thinking")
        font.family: card.widget.doing !== "" ? Style.font.monoFamily || Style.font.family : Style.font.family
        font.pixelSize: Style.font.bodySmall
        opacity: card.widget.doing !== "" ? 1 : card.faint
      }
      PillButton {
        id: stopBtn
        anchors.right: parent.right
        anchors.verticalCenter: parent.verticalCenter
        text: card.words.t("card.stop")
        onClicked: card.widget.stop()
      }
    }
    Item {
      visible: card.widget.restartNeeded
      width: parent.width
      height: Math.max(restartLine.implicitHeight, restartBtn.visible ? restartBtn.implicitHeight : 0)

      Plain {
        id: restartLine
        anchors.left: parent.left
        anchors.right: restartBtn.visible ? restartBtn.left : parent.right
        anchors.rightMargin: restartBtn.visible ? Style.space(8) : 0
        anchors.verticalCenter: parent.verticalCenter
        text: card.words.t(card.widget.running ? "card.restart.busy" : "card.restart")
        font.pixelSize: Style.font.bodySmall
        opacity: card.widget.running ? card.faint : 1
      }
      PillButton {
        id: restartBtn
        visible: !card.widget.running
        anchors.right: parent.right
        anchors.verticalCenter: parent.verticalCenter
        text: card.words.t("card.restart.button")
        strong: true
        onClicked: card.widget.restart()
      }
    }
  }

  // Consolidated decision-filtered For you hub: grouped into Needs you and FYI,
  // with direct Open, Reminder checkboxes, 1-click configured actions, Ask Ghost, Refresh, Dismiss, and Undo ledger.
  Column {
    visible: card.widget.forYouCount > 0 || card.widget.forYouItems.length > 0 || card.widget.forYouActions.length > 0
    width: parent.width
    spacing: Style.space(4)

    PanelSeparator { foreground: card.ink }
    Item {
      width: parent.width
      height: forYouTitle.implicitHeight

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
      spacing: Style.space(1)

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
      spacing: Style.space(1)

      Plain {
        visible: card.widget.forYouNeeds.length > 0
        width: parent.width
        topPadding: Style.space(2)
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
      leftPadding: Style.space(4)
      text: card.words.tn("card.foryou.more", card.widget.forYouMore).arg(card.widget.forYouMore)
      font.pixelSize: Style.font.caption
      opacity: card.faint
    }
    // Collapsible Handled by Ghost drawer: recent auto-executed and shadow-mode (dryRun) actions with Apply/Undo.
    Column {
      visible: card.widget.forYouActions.length > 0
      width: parent.width
      spacing: Style.space(2)

      Rectangle {
        width: parent.width
        height: handledHeader.implicitHeight + Style.space(6)
        radius: Style.cornerRadius
        color: handledMouse.containsMouse ? Style.hoverFill : "transparent"

        Plain {
          id: handledHeader
          anchors.left: parent.left
          anchors.leftMargin: Style.space(4)
          anchors.right: handledArrow.left
          anchors.rightMargin: Style.space(6)
          anchors.verticalCenter: parent.verticalCenter
          text: card.words.tn("card.foryou.handled", card.widget.forYouActions.length).arg(Commons.I18n.formatNumber(card.widget.forYouActions.length))
          font.pixelSize: Style.font.bodySmall
          opacity: card.faint
        }
        Plain {
          id: handledArrow
          width: Math.max(implicitWidth, Style.font.bodySmall)
          horizontalAlignment: Text.AlignHCenter
          anchors.right: parent.right
          anchors.rightMargin: Style.space(4)
          anchors.verticalCenter: parent.verticalCenter
          text: card.widget.forYouActionsOpen ? "▴" : "▾"
          font.pixelSize: Style.font.bodySmall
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
            anchors.leftMargin: Style.space(4)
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
            anchors.rightMargin: Style.space(4)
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
    spacing: Style.space(2)

    Rectangle {
      width: parent.width
      height: waitingLine.implicitHeight + Style.space(6)
      radius: Style.cornerRadius
      color: waitingMouse.containsMouse ? Style.hoverFill : "transparent"

      Plain {
        id: waitingLine
        anchors.left: parent.left
        anchors.leftMargin: Style.space(4)
        anchors.right: waitingArrow.left
        anchors.rightMargin: Style.space(6)
        anchors.verticalCenter: parent.verticalCenter
        text: card.words.tn("card.waiting", card.widget.waiting).arg(card.widget.waiting)
        font.pixelSize: Style.font.bodySmall
        opacity: card.faint
      }
      Plain {
        id: waitingArrow
        width: Math.max(implicitWidth, Style.font.bodySmall)
        horizontalAlignment: Text.AlignHCenter
        anchors.right: parent.right
        anchors.rightMargin: Style.space(4)
        anchors.verticalCenter: parent.verticalCenter
        text: card.widget.arrivedOpen ? "▴" : "▾"
        font.pixelSize: Style.font.bodySmall
        opacity: card.faint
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
        leftPadding: Style.space(4)
        text: modelData.source + " · " + (modelData.from !== "" ? modelData.from + ": " : "") + modelData.line
        font.pixelSize: Style.font.caption
        opacity: card.faint
        wrapMode: Text.WordWrap
        maximumLineCount: 2
      }
    }
    Plain {
      visible: card.widget.arrivedOpen && card.widget.arrivedMore > 0
      width: parent.width
      leftPadding: Style.space(4)
      text: card.words.tn("card.waiting.more", card.widget.arrivedMore).arg(card.widget.arrivedMore)
      font.pixelSize: Style.font.caption
      opacity: card.faint
    }
  }

  // Compact footer: `agy` model, decision model, and remote reach under one divider.
  Column {
    visible: card.widget.state_ !== "away"
    width: parent.width
    spacing: Style.space(2)

    PanelSeparator { foreground: card.ink }

    CompactRow {
      label: card.words.t("card.model")
      value: card.widget.answering !== "" ? card.widget.answering
        : card.widget.chosen !== "" ? card.widget.chosen
        : card.words.t("model.none")
      glyph: card.picking ? "▴" : "▾"
      active: card.picking
      dimValue: card.widget.answering === "" && card.widget.chosen === ""
      onActivated: card.picking = !card.picking
    }
    Column {
      visible: card.picking
      width: parent.width
      spacing: Style.space(4)

      Flow {
        width: parent.width
        spacing: Style.space(4)

        PillButton {
          text: card.words.t("card.model.default")
          active: card.widget.chosen === ""
          onClicked: { card.widget.chooseDefault(); card.picking = false }
        }
      }
      // Available `agy` models, a few rows high: the list scrolls.
      ListView {
        id: list
        visible: card.widget.models.length > 0
        width: parent.width
        height: card.listHeight(count, spacing)
        spacing: Style.space(2)
        clip: true
        boundsBehavior: Flickable.StopAtBounds
        model: card.widget.models

        delegate: Rectangle {
          id: row
          required property var modelData
          readonly property bool inUse: card.widget.chosen === modelData.id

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
            text: row.modelData.name
            font.pixelSize: Style.font.bodySmall
            font.bold: row.inUse
          }
          MouseArea {
            id: rowMouse
            anchors.fill: parent
            hoverEnabled: true
            cursorShape: Qt.PointingHandCursor
            onClicked: { card.widget.choose(row.modelData.id); card.picking = false }
          }
        }
      }
    }

    CompactRow {
      label: card.words.t("card.decision")
      value: card.widget.decisionAnswering !== "" ? card.widget.decisionAnswering
        : card.widget.decisionChosen !== "" ? card.widget.decisionChosen
        : card.words.t("decision.none")
      glyph: card.pickingDecision ? "▴" : "▾"
      active: card.pickingDecision
      dimValue: card.widget.decisionAnswering === "" && card.widget.decisionChosen === ""
      onActivated: card.pickingDecision = !card.pickingDecision
    }
    Column {
      visible: card.pickingDecision
      width: parent.width
      spacing: Style.space(4)

      Flow {
        width: parent.width
        spacing: Style.space(4)

        PillButton {
          text: card.words.t("card.model.local")
          active: card.widget.decisionIsLocal && card.widget.decisionChosen === ""
          onClicked: { card.widget.chooseDecisionLocal(); card.pickingDecision = false }
        }
        Repeater {
          model: card.widget.decisionProviders

          delegate: PillButton {
            required property string modelData
            text: modelData
            active: modelData === card.widget.decisionShowing
            onClicked: { card.widget.decisionProvider = modelData }
          }
        }
      }
      ListView {
        id: decisionList
        visible: card.listedDecisions.length > 0
        width: parent.width
        height: card.listHeight(count, spacing)
        spacing: Style.space(2)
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
            font.pixelSize: Style.font.bodySmall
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
    }

    CompactRow {
      id: reachRow
      readonly property bool reachable: !!card.widget.reach && card.widget.reach.on && card.widget.reach.host !== ""
      readonly property bool copies: reachable && card.widget.reach.link !== ""
      property bool copied: false

      label: card.words.t("card.reach")
      value: !card.widget.reach ? card.words.t("reach.checking")
        : reachRow.copied ? card.words.t("reach.copied")
        : reachRow.reachable ? card.widget.reach.host
        : card.words.t("reach.off")
      glyph: reachRow.copies ? (reachRow.copied ? "󰄬" : "󰆏") : ""
      interactive: reachRow.copies
      dimValue: !reachRow.reachable && !reachRow.copied
      glyphStrong: reachRow.copied
      onActivated: { card.widget.copyLink(); reachRow.copied = true; copiedFor.restart() }

      // It says that it copied, for a moment.
      Timer { id: copiedFor; interval: 1600; onTriggered: reachRow.copied = false }
    }
  }
}
