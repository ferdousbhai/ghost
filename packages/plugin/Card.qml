// What drops from the bar on hover, on click when For you waits, or on right
// click for Ghost settings: open questions, unread parallel replies, running
// status, curated For you triage, model/fallback order, decision model, and
// remote reach. Everything it shows comes from Widget.qml.
//
// Every text here is Plain (`Text.PlainText`), which never reads words as markup.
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
  readonly property bool compact: card.widget.hoverPreview === true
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

  function runtimeLabel(id) {
    if (id === "local") return card.words.t("card.model.local")
    if (id === "agy") return card.words.t("card.model.agy")
    if (id === "claude") return card.words.t("card.model.claude")
    if (id === "codex") return card.words.t("card.model.codex")
    return id
  }
  function runtimeQuota(rt) {
    if (!rt.available) return card.words.t("card.model.quota.off")
    if (rt.exhausted) return card.words.t("card.model.quota.exhausted")
    if (rt.hasQuota) return card.words.t("card.model.quota.left").arg(rt.remainingPercent)
    return card.words.t("card.model.quota.ready")
  }

  function actionLabel(name) {
    if (name === "archive") return card.words.t("action.archive")
    if (name === "spam") return card.words.t("action.spam")
    if (name === "trash") return card.words.t("action.trash")
    if (name === "block") return card.words.t("action.block")
    if (name === "done") return card.words.t("action.done")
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

  // Rounded-square icon action button shown on For you row hover (Ask Ghost, Snooze 24h, Archive, Mark done).
  component IconTile: Rectangle {
    id: tile
    required property string glyph
    property string tooltip: ""
    signal clicked()

    width: Style.space(26)
    height: width
    radius: Math.max(Style.cornerRadius, Style.space(6))
    color: Qt.alpha(card.ink, tileMouse.containsMouse ? 0.22 : 0.12)

    Plain {
      anchors.centerIn: parent
      text: tile.glyph
      font.pixelSize: Style.font.body
      opacity: tileMouse.containsMouse ? 1 : 0.8
    }
    PanelToolTip {
      visible: tileMouse.containsMouse && tile.tooltip !== ""
      text: tile.tooltip
    }
    MouseArea {
      id: tileMouse
      anchors.fill: parent
      hoverEnabled: true
      cursorShape: Qt.PointingHandCursor
      onClicked: tile.clicked()
    }
  }

  // One curated For you row: full-width clickable body (opens in app/browser/editor, or prefills ghost-bar
  // if no direct open target exists), and hover-revealed Ask Ghost, Snooze (24h), Archive (when configured), and Mark done icons.
  component ForYouRow: Item {
    id: fyRow
    required property var item
    property int rowIndex: 0
    readonly property var entry: item && typeof item === "object" ? item : ({})
    readonly property string metaText: {
      var parts = []
      if (entry.source) parts.push(entry.source)
      if (entry.from) parts.push(entry.from)
      if (entry.due) parts.push(entry.due)
      return parts.join(" · ")
    }

    width: card.width
    height: fyBody.implicitHeight + Style.space(8)

    HoverHandler { id: fyHover }

    Rectangle {
      visible: fyRow.rowIndex > 0
      anchors.top: parent.top
      anchors.left: parent.left
      anchors.right: parent.right
      height: 1
      color: Qt.alpha(card.ink, 0.08)
    }
    Rectangle {
      anchors.fill: parent
      radius: Style.cornerRadius
      color: fyHover.hovered ? Style.hoverFill : "transparent"
    }
    Column {
      id: fyBody
      anchors.left: parent.left
      anchors.leftMargin: Style.space(4)
      anchors.right: fyActions.width > 0 ? fyActions.left : parent.right
      anchors.rightMargin: fyActions.width > 0 ? Style.space(8) : Style.space(4)
      anchors.verticalCenter: parent.verticalCenter
      spacing: Style.space(1)

      Plain {
        width: parent.width
        text: fyRow.entry.title || ""
        font.pixelSize: Style.font.bodySmall
        opacity: 0.95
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
      anchors.right: fyActions.width > 0 ? fyActions.left : parent.right
      anchors.top: parent.top
      anchors.bottom: parent.bottom
      acceptedButtons: Qt.LeftButton
      cursorShape: Qt.PointingHandCursor
      onClicked: {
        if (!fyRow.entry.id) return
        if (!fyRow.entry.canOpen) card.widget.prefillForYou(fyRow.entry.id)
        else card.widget.openForYou(fyRow.entry.id)
      }
    }
    Row {
      id: fyActions
      anchors.right: parent.right
      anchors.rightMargin: Style.space(4)
      anchors.verticalCenter: parent.verticalCenter
      spacing: Style.space(4)

      // Ask Ghost: opens ghost-bar prefilled with this item's id so the owner decides what to ask.
      IconTile {
        visible: fyHover.hovered
        anchors.verticalCenter: parent.verticalCenter
        glyph: "󰊠"
        tooltip: card.words.t("card.foryou.ask")
        onClicked: if (fyRow.entry.id) card.widget.prefillForYou(fyRow.entry.id)
      }
      // Snooze for 24h: hides the item until tomorrow, then automatically resurfaces it.
      IconTile {
        visible: fyHover.hovered
        anchors.verticalCenter: parent.verticalCenter
        glyph: "󰒲"
        tooltip: card.words.t("card.foryou.snooze")
        onClicked: if (fyRow.entry.id) card.widget.snoozeForYou(fyRow.entry.id)
      }
      // Archive in app: shown only for sources that configure a native archive action.
      IconTile {
        visible: fyHover.hovered && fyRow.entry.canArchive === true
        anchors.verticalCenter: parent.verticalCenter
        glyph: "󱉚"
        tooltip: card.words.t("card.foryou.archive")
        onClicked: if (fyRow.entry.id) card.widget.archiveForYou(fyRow.entry.id)
      }
      // Mark done: ticks off a Markdown reminder or checks off any item handled on your own (undoable).
      IconTile {
        visible: fyHover.hovered
        anchors.verticalCenter: parent.verticalCenter
        glyph: "󰄬"
        tooltip: card.words.t("card.foryou.done")
        onClicked: if (fyRow.entry.id) card.widget.doneForYou(fyRow.entry.id)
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
    visible: !card.compact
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
        color: card.widget.conversationUrgent ? Commons.Color.urgent : card.ink
      }
    }
  }

  // Selected option values while answering a multi-select question inline in the card.
  property var pickedOptions: ({})
  property int pickedCount: 0
  Connections {
    target: card.widget
    function onQuestionIdChanged() {
      card.pickedOptions = ({})
      card.pickedCount = 0
    }
  }
  function toggleOption(value) {
    if (value === "__proto__" || value === "constructor" || value === "prototype") return
    var next = Object.assign(Object.create(null), card.pickedOptions)
    if (Object.prototype.hasOwnProperty.call(next, value)) delete next[value]
    else next[value] = true
    card.pickedOptions = next
    card.pickedCount = Object.keys(next).length
  }
  function submitMulti() {
    var chosen = Object.keys(card.pickedOptions)
    if (chosen.length === 0) return
    card.widget.answerMulti(chosen)
  }

  // Only show the separate running-status row when work is happening outside a lone inline question.
  readonly property bool showRunningRow: card.widget.running && (card.widget.questionText === "" || card.widget.runningCount > 1)

  // Its question, and the answers it offers: a click gives one (or toggles multi-select), or jump straight to Ghost.
  Column {
    visible: card.widget.questionText !== ""
    width: parent.width
    spacing: Style.space(4)

    PanelSeparator { visible: !card.compact; foreground: card.ink }
    Item {
      width: parent.width
      height: Math.max(questionTitle.implicitHeight, questionBtns.implicitHeight)

      PanelSectionHeader {
        id: questionTitle
        anchors.left: parent.left
        anchors.verticalCenter: parent.verticalCenter
        width: parent.width - questionBtns.width - Style.space(8)
        text: card.widget.questionCount > 1
          ? card.words.tn("card.question.many", card.widget.questionCount).arg(card.widget.questionCount)
          : card.words.t("card.question")
        foreground: card.ink
        elide: Text.ElideRight
      }
      Row {
        id: questionBtns
        anchors.right: parent.right
        anchors.verticalCenter: parent.verticalCenter
        spacing: Style.space(4)

        PillButton {
          visible: card.widget.questionCount <= 1 && card.widget.questionMultiSelect && card.pickedCount > 0
          text: card.words.t("card.answer.send")
          onClicked: card.submitMulti()
        }
        PillButton {
          text: card.widget.questionCount > 1 ? card.words.t("card.answer.open") : card.words.t("card.type")
          onClicked: card.widget.summon()
        }
        PillButton {
          visible: card.widget.running && !card.showRunningRow
          text: card.words.t("card.stop")
          onClicked: card.widget.stop()
        }
      }
    }
    Plain {
      width: parent.width
      text: card.widget.questionText
      font.pixelSize: Style.font.bodySmall
      font.bold: true
      wrapMode: Text.WordWrap
      maximumLineCount: 6
    }
    Rectangle {
      visible: card.widget.questionSaid !== ""
      width: card.width
      height: contextText.implicitHeight + Style.space(10)
      radius: Style.cornerRadius
      color: Qt.alpha(card.ink, 0.04)
      border.width: 1
      border.color: Qt.alpha(card.ink, 0.14)

      Plain {
        id: contextText
        anchors.left: parent.left
        anchors.right: parent.right
        anchors.margins: Style.space(6)
        anchors.verticalCenter: parent.verticalCenter
        text: card.widget.questionSaid
        font.pixelSize: Style.font.caption
        opacity: 0.9
        wrapMode: Text.WordWrap
        maximumLineCount: 30
      }
    }
    Repeater {
      model: card.widget.questionDrafts

      delegate: Rectangle {
        id: draftRow
        required property var modelData
        width: card.width
        height: draftCol.implicitHeight + Style.space(8)
        radius: Style.cornerRadius
        color: Qt.alpha(card.ink, 0.04)
        border.width: 1
        border.color: Qt.alpha(card.ink, 0.16)

        Column {
          id: draftCol
          anchors.left: parent.left
          anchors.right: parent.right
          anchors.margins: Style.space(6)
          anchors.verticalCenter: parent.verticalCenter
          spacing: Style.space(2)

          Item {
            width: parent.width
            height: Math.max(draftName.implicitHeight, draftOpenBtn.implicitHeight)

            Plain {
              id: draftName
              anchors.left: parent.left
              anchors.right: draftOpenBtn.left
              anchors.rightMargin: Style.space(6)
              anchors.verticalCenter: parent.verticalCenter
              text: draftRow.modelData.title
              font.pixelSize: Style.font.caption
              font.bold: true
              opacity: 0.85
            }
            PillButton {
              id: draftOpenBtn
              anchors.right: parent.right
              anchors.verticalCenter: parent.verticalCenter
              text: card.words.t("card.open")
              onClicked: card.widget.openDraft(draftRow.modelData.app, draftRow.modelData.id)
            }
          }
          Plain {
            width: parent.width
            text: draftRow.modelData.text
            font.pixelSize: Style.font.caption
            opacity: card.faint
            wrapMode: Text.WordWrap
            maximumLineCount: card.widget.questionDrafts.length > 1 ? 4 : 8
          }
        }
      }
    }
    Repeater {
      model: card.widget.questionCount > 1 ? [] : card.widget.options

      delegate: Rectangle {
        id: option
        required property var modelData
        required property int index
        readonly property bool isPicked: card.widget.questionMultiSelect && card.pickedOptions[option.modelData.value] === true

        width: card.width
        height: optionCol.implicitHeight + Style.space(8)
        radius: Style.cornerRadius
        color: option.isPicked ? Qt.alpha(Commons.Color.accent, 0.18) : optionMouse.containsMouse ? Style.hoverFill : "transparent"
        border.width: 1
        border.color: option.isPicked ? Qt.alpha(Commons.Color.accent, 0.7) : Qt.alpha(card.ink, optionMouse.containsMouse ? 0.45 : 0.18)

        Column {
          id: optionCol
          anchors.left: parent.left
          anchors.right: parent.right
          anchors.leftMargin: Style.spacing.controlPaddingX
          anchors.rightMargin: Style.spacing.controlPaddingX
          anchors.verticalCenter: parent.verticalCenter
          spacing: meaning.visible ? Style.space(2) : 0

          Plain {
            id: label
            width: parent.width
            text: (card.widget.questionMultiSelect ? (option.isPicked ? "󰄲 " : "󰄱 ") : "") + option.modelData.label
            font.pixelSize: Style.font.bodySmall
            // The ghost lists the answer it recommends first.
            font.bold: option.index === 0 || option.isPicked
            wrapMode: Text.WordWrap
            maximumLineCount: 4
          }
          Plain {
            id: meaning
            visible: option.modelData.description !== ""
            width: parent.width
            text: option.modelData.description
            font.pixelSize: Style.font.caption
            opacity: card.faint
            wrapMode: Text.WordWrap
            maximumLineCount: 3
          }
        }
        MouseArea {
          id: optionMouse
          anchors.fill: parent
          hoverEnabled: true
          cursorShape: Qt.PointingHandCursor
          onClicked: {
            if (card.widget.questionMultiSelect) card.toggleOption(option.modelData.value)
            else card.widget.answer(option.modelData.value)
          }
        }
      }
    }
  }

  // Live status banners: running turn (inline Stop) and pending update (inline Restart) under one divider.
  Column {
    visible: card.showRunningRow || card.widget.restartNeeded
    width: parent.width
    spacing: Style.space(4)

    PanelSeparator { visible: !card.compact || card.widget.questionText !== ""; foreground: card.ink }
    Item {
      visible: card.showRunningRow
      width: parent.width
      height: Math.max(doingLine.implicitHeight, stopBtn.implicitHeight)

      Plain {
        id: doingLine
        anchors.left: parent.left
        anchors.right: stopBtn.left
        anchors.rightMargin: Style.space(8)
        anchors.verticalCenter: parent.verticalCenter
        text: (card.widget.runningCount > 1 ? card.widget.runningCount + " · " : "") + (card.widget.doing !== "" ? card.widget.doing : card.words.t("doing.thinking"))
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

  // Dedicated Replies / Waiting section ABOVE For you: lists unread/failed/asking parallel chat lanes
  // separately from decision-scored external For you items. Clicking a row jumps straight to that lane in ghost-bar.
  Column {
    visible: card.widget.unreadLanes.length > 0
    width: parent.width
    spacing: Style.space(4)

    PanelSeparator {
      visible: !card.compact || card.widget.questionText !== "" || card.showRunningRow || card.widget.restartNeeded
      foreground: card.ink
    }
    Item {
      width: parent.width
      height: Math.max(repliesTitle.implicitHeight, repliesChatBtn.implicitHeight)

      PanelSectionHeader {
        id: repliesTitle
        anchors.left: parent.left
        anchors.verticalCenter: parent.verticalCenter
        width: parent.width - repliesChatBtn.width - Style.space(8)
        text: card.words.tn("card.replies", card.widget.unreadLanes.length).arg(Commons.I18n.formatNumber(card.widget.unreadLanes.length))
        foreground: card.ink
        elide: Text.ElideRight
      }
      PillButton {
        id: repliesChatBtn
        anchors.right: parent.right
        anchors.verticalCenter: parent.verticalCenter
        text: card.words.t("card.chat")
        onClicked: card.widget.summon()
      }
    }
    Column {
      width: parent.width
      spacing: 0

      Repeater {
        model: card.widget.unreadLanes
        delegate: Item {
          id: replyRow
          required property var modelData
          required property int index
          width: card.width
          height: replyBody.implicitHeight + Style.space(8)

          Rectangle {
            visible: replyRow.index > 0
            anchors.top: parent.top
            anchors.left: parent.left
            anchors.right: parent.right
            height: 1
            color: Qt.alpha(card.ink, 0.08)
          }
          Rectangle {
            anchors.fill: parent
            radius: Style.cornerRadius
            color: replyMouse.containsMouse ? Style.hoverFill : "transparent"
          }
          Plain {
            id: replyDot
            anchors.left: parent.left
            anchors.leftMargin: Style.space(4)
            anchors.verticalCenter: parent.verticalCenter
            text: "●"
            font.pixelSize: Style.font.caption
            color: Commons.Color.urgent
          }
          Column {
            id: replyBody
            anchors.left: replyDot.right
            anchors.leftMargin: Style.space(6)
            anchors.right: parent.right
            anchors.rightMargin: Style.space(4)
            anchors.verticalCenter: parent.verticalCenter
            spacing: Style.space(1)

            Plain {
              width: parent.width
              text: replyRow.modelData.title || replyRow.modelData.lane
              font.pixelSize: Style.font.bodySmall
              font.bold: true
              opacity: 0.95
            }
            Plain {
              visible: (replyRow.modelData.preview || "") !== ""
              width: parent.width
              text: replyRow.modelData.preview || ""
              font.pixelSize: Style.font.caption
              color: replyRow.modelData.failed ? Commons.Color.urgent : card.ink
              opacity: replyRow.modelData.failed ? 0.95 : card.faint
            }
          }
          MouseArea {
            id: replyMouse
            anchors.fill: parent
            hoverEnabled: true
            cursorShape: Qt.PointingHandCursor
            onClicked: card.widget.openLane(replyRow.modelData.lane)
          }
        }
      }
    }
  }

  // Consolidated decision-filtered For you list (compact popover; right-click opens Ghost settings):
  // full-width lined items with hover-revealed Ask Ghost, Snooze, and Done/Archive/Dismiss icons, Refresh, and Undo ledger.
  Column {
    visible: card.compact && (card.widget.forYouCount > 0 || card.widget.forYouItems.length > 0 || card.widget.forYouActions.length > 0)
    width: parent.width
    spacing: Style.space(4)

    PanelSeparator {
      visible: card.widget.questionText !== "" || card.showRunningRow || card.widget.restartNeeded || card.widget.unreadLanes.length > 0
      foreground: card.ink
    }
    Item {
      width: parent.width
      height: Math.max(forYouTitle.implicitHeight, forYouHeaderRight.implicitHeight)

      PanelSectionHeader {
        id: forYouTitle
        anchors.left: parent.left
        anchors.verticalCenter: parent.verticalCenter
        width: parent.width - forYouHeaderRight.width - Style.space(8)
        text: card.words.tn("card.foryou", card.widget.forYouCount).arg(Commons.I18n.formatNumber(card.widget.forYouCount))
        foreground: card.ink
        elide: Text.ElideRight
      }
      Row {
        id: forYouHeaderRight
        anchors.right: parent.right
        anchors.verticalCenter: parent.verticalCenter
        spacing: Style.space(8)

        PillButton {
          visible: card.widget.forYouCount > 0 && card.widget.answering !== ""
          anchors.verticalCenter: parent.verticalCenter
          opacity: card.widget.forYouHandling ? card.faint : 1
          text: card.widget.forYouHandling ? card.words.t("card.foryou.handling") : card.words.t("card.foryou.handleAll")
          onClicked: card.widget.handleAllForYou()
        }
        PillButton {
          visible: card.widget.unreadLanes.length === 0
          anchors.verticalCenter: parent.verticalCenter
          text: card.words.t("card.chat")
          onClicked: card.widget.summon()
        }
        Plain {
          id: forYouRefresh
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
    }
    Plain {
      visible: card.widget.forYouError !== ""
      width: parent.width
      leftPadding: Style.space(4)
      text: card.widget.forYouError
      color: Commons.Color.urgent
      font.pixelSize: Style.font.caption
      wrapMode: Text.WordWrap
      maximumLineCount: 2
    }
    Column {
      visible: card.widget.forYouItems.length > 0
      width: parent.width
      spacing: 0

      Repeater {
        model: card.widget.forYouItems
        delegate: ForYouRow {
          required property var modelData
          required property int index
          item: modelData
          rowIndex: index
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
    // Collapsible Handled drawer: recent owner check-offs, auto-executed actions, and shadow-mode (dryRun) proposals with Apply/Undo.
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
                  ? card.words.t("card.foryou.would").arg(card.actionLabel(actRow.modelData.action)).arg(actRow.modelData.source).arg(actRow.modelData.confidence)
                  : actRow.modelData.action === "done"
                    ? (actRow.modelData.evidence !== ""
                      ? card.words.t("card.foryou.autoDone").arg(actRow.modelData.source).arg(actRow.modelData.evidence).arg(actRow.modelData.confidence)
                      : card.words.t("card.foryou.actedPlain").arg(card.actionLabel(actRow.modelData.action)).arg(actRow.modelData.source))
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

  // What arrived and waits: shown in the right-click card only when For you is empty.
  Column {
    visible: !card.compact && card.widget.forYouCount === 0 && card.widget.waiting > 0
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

  // Compact footer: active model, fallback order, decision model, and remote reach under one divider.
  Column {
    visible: !card.compact && card.widget.state_ !== "away"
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
        PillButton {
          text: card.words.t("card.model.local")
          active: card.widget.chosen === "local"
          onClicked: { card.widget.chooseLocal(); card.picking = false }
        }
        PillButton {
          text: card.words.t("card.model.agy")
          active: card.widget.chosen === "agy"
          onClicked: { card.widget.chooseAgy(); card.picking = false }
        }
        PillButton {
          text: card.words.t("card.model.claude")
          active: card.widget.chosen === "claude"
          onClicked: { card.widget.chooseClaude(); card.picking = false }
        }
        PillButton {
          text: card.words.t("card.model.codex")
          active: card.widget.chosen === "codex"
          onClicked: { card.widget.chooseCodex(); card.picking = false }
        }
      }
      // Quota-aware automatic fallback priority order with inline ↑/↓ reordering.
      Column {
        visible: card.widget.runtimes.length > 0
        width: parent.width
        spacing: Style.space(2)

        Item {
          width: parent.width
          height: orderHeader.implicitHeight

          Plain {
            id: orderHeader
            anchors.left: parent.left
            anchors.verticalCenter: parent.verticalCenter
            text: card.words.t("card.model.order")
            font.pixelSize: Style.font.caption
            opacity: card.faint
          }
          Plain {
            visible: card.widget.customOrder
            anchors.right: parent.right
            anchors.verticalCenter: parent.verticalCenter
            text: card.words.t("card.model.order.reset")
            font.pixelSize: Style.font.caption
            opacity: resetOrderMouse.containsMouse ? 1 : card.faint
            MouseArea {
              id: resetOrderMouse
              anchors.fill: parent
              anchors.margins: -Style.space(4)
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: card.widget.resetModelOrder()
            }
          }
        }
        Repeater {
          model: card.picking ? card.widget.runtimes : []

          delegate: Item {
            id: rtRow
            required property var modelData
            required property int index

            width: card.width
            height: Style.font.bodySmall + Style.space(6)

            Plain {
              id: rtName
              anchors.left: parent.left
              anchors.leftMargin: Style.space(4)
              anchors.verticalCenter: parent.verticalCenter
              text: (rtRow.index + 1) + ". " + card.runtimeLabel(rtRow.modelData.id)
              font.pixelSize: Style.font.bodySmall
              font.bold: rtRow.modelData.active
              opacity: rtRow.modelData.available ? (rtRow.modelData.exhausted ? 0.55 : 1) : 0.45
            }
            Plain {
              anchors.left: rtName.right
              anchors.leftMargin: Style.space(8)
              anchors.right: rtBtns.left
              anchors.rightMargin: Style.space(6)
              anchors.verticalCenter: parent.verticalCenter
              horizontalAlignment: LayoutMirroring.enabled ? Text.AlignLeft : Text.AlignRight
              text: card.runtimeQuota(rtRow.modelData)
              font.pixelSize: Style.font.caption
              color: rtRow.modelData.exhausted ? Commons.Color.urgent : card.ink
              opacity: rtRow.modelData.exhausted ? 0.95 : card.faint
            }
            Row {
              id: rtBtns
              anchors.right: parent.right
              anchors.rightMargin: Style.space(2)
              anchors.verticalCenter: parent.verticalCenter
              spacing: Style.space(2)

              Rectangle {
                readonly property bool canUp: rtRow.index > 0
                width: Style.space(20)
                height: Style.space(20)
                radius: Style.cornerRadius
                color: canUp && upMouse.containsMouse ? Style.hoverFill : "transparent"
                Plain {
                  anchors.centerIn: parent
                  text: "↑"
                  font.pixelSize: Style.font.caption
                  opacity: parent.canUp ? (upMouse.containsMouse ? 1 : 0.75) : 0.25
                }
                MouseArea {
                  id: upMouse
                  anchors.fill: parent
                  enabled: parent.canUp
                  hoverEnabled: true
                  cursorShape: parent.canUp ? Qt.PointingHandCursor : Qt.ArrowCursor
                  onClicked: card.widget.moveRuntime(rtRow.modelData.id, -1)
                }
              }
              Rectangle {
                readonly property bool canDown: rtRow.index < card.widget.runtimes.length - 1
                width: Style.space(20)
                height: Style.space(20)
                radius: Style.cornerRadius
                color: canDown && downMouse.containsMouse ? Style.hoverFill : "transparent"
                Plain {
                  anchors.centerIn: parent
                  text: "↓"
                  font.pixelSize: Style.font.caption
                  opacity: parent.canDown ? (downMouse.containsMouse ? 1 : 0.75) : 0.25
                }
                MouseArea {
                  id: downMouse
                  anchors.fill: parent
                  enabled: parent.canDown
                  hoverEnabled: true
                  cursorShape: parent.canDown ? Qt.PointingHandCursor : Qt.ArrowCursor
                  onClicked: card.widget.moveRuntime(rtRow.modelData.id, 1)
                }
              }
            }
          }
        }
      }
      // Available models across installed runtimes, a few rows high: the list scrolls.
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
            anchors.right: rowWhere.left
            anchors.leftMargin: Style.spacing.controlPaddingX
            anchors.rightMargin: Style.space(6)
            anchors.verticalCenter: parent.verticalCenter
            text: row.modelData.name
            font.pixelSize: Style.font.bodySmall
            font.bold: row.inUse
          }
          Plain {
            id: rowWhere
            anchors.right: parent.right
            anchors.rightMargin: Style.spacing.controlPaddingX
            anchors.verticalCenter: parent.verticalCenter
            text: row.modelData.runtime !== "" && row.modelData.cloud
              ? card.runtimeLabel(row.modelData.runtime)
              : card.words.t(row.modelData.cloud ? "card.model.cloud" : "card.model.local")
            font.pixelSize: Style.font.caption
            opacity: card.faint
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
