// What drops from the bar:
// - Hover (`compact`): activity preview (open questions, parallel working runs,
//   open/unhanded-off threads, and pending update notice).
// - Right click (`!compact`): settings not shown on left click (update/restart,
//   model & fallback order, decision model, and remote reach).
// Everything it shows comes from Widget.qml.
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
    if (id.indexOf("api:") === 0) return id.slice(4) + " · " + card.words.t("card.model.api")
    return id
  }
  function accountMeta(acct) {
    if (acct.auth === "api") {
      if (!acct.available) return card.words.t("card.model.quota.off")
      return acct.defaultModel !== "" ? card.words.t("card.model.api") + " · " + acct.defaultModel : card.words.t("card.model.api")
    }
    if (!acct.available || acct.signedOut) return card.words.t("card.model.signin")
    if (acct.exhausted) return card.words.t("card.model.quota.exhausted")
    var parts = []
    if (acct.plan !== "") parts.push(acct.plan)
    if (acct.hasQuota) parts.push(card.words.t("card.model.quota.left").arg(acct.remainingPercent))
    return parts.length > 0 ? parts.join(" · ") : card.words.t("card.model.quota.ready")
  }
  // A cloud runtime that is not installed or whose sign-in lapsed is signed in to from its row;
  // an absent local model is set up from its row too.
  function needsSignIn(rt) {
    return rt.id !== "local" && (!rt.available || rt.signedOut)
  }
  function needsLocalSetup(rt) {
    return rt.id === "local" && !rt.available
  }
  function runtimeQuota(rt) {
    if (card.needsSignIn(rt)) return card.words.t("card.model.signin")
    if (card.needsLocalSetup(rt)) return card.words.t("card.model.setup")
    if (!rt.available) return card.words.t("card.model.quota.off")
    if (rt.exhausted) return card.words.t("card.model.quota.exhausted")
    if (rt.hasQuota) return card.words.t("card.model.quota.left").arg(rt.remainingPercent)
    return card.words.t("card.model.quota.ready")
  }

  component Plain: Text {
    textFormat: Text.PlainText
    color: card.ink
    font.family: Style.font.family
    font.pixelSize: Style.font.body
    elide: Text.ElideRight
    maximumLineCount: 1
  }

  // Compact inline bordered action button used across banners and picker chips.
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

  // Show Working whenever parallel runs are active outside a lone inline question.
  readonly property bool showRunningRow: card.widget.running && (card.widget.questionText === "" || card.widget.runningCount > 1)
  readonly property bool showWorkingSection: card.widget.workingLanes.length > 0 || card.showRunningRow

  // Hover-only: active question, and the answers it offers (left click opens Ghost directly to it).
  Column {
    visible: card.compact && card.widget.questionText !== ""
    width: parent.width
    spacing: Style.space(4)

    Item {
      width: parent.width
      height: Math.max(questionTitle.implicitHeight, questionBtns.implicitHeight)

      PanelSectionHeader {
        id: questionTitle
        anchors.left: parent.left
        anchors.verticalCenter: parent.verticalCenter
        width: parent.width - questionBtns.width - Style.space(8)
        text: {
          var base = card.widget.questionCount > 1
            ? card.words.tn("card.question.many", card.widget.questionCount).arg(card.widget.questionCount)
            : card.words.t("card.question")
          return card.widget.questionTitle !== "" ? base + " · " + card.widget.questionTitle : base
        }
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
          onClicked: card.widget.openQuestionLane()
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
        color: option.isPicked ? Qt.alpha("#e0af68", 0.18) : optionMouse.containsMouse ? Style.hoverFill : "transparent"
        border.width: 1
        border.color: option.isPicked ? Qt.alpha("#e0af68", 0.72) : Qt.alpha(card.ink, optionMouse.containsMouse ? 0.45 : 0.18)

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

  // Hover-only: working right now (parallel runs with live `doing` status, click to jump to that lane, per-lane Stop).
  Column {
    visible: card.compact && card.showWorkingSection
    width: parent.width
    spacing: Style.space(4)

    PanelSeparator { visible: card.widget.questionText !== ""; foreground: card.ink }
    Item {
      width: parent.width
      height: Math.max(workingTitle.implicitHeight, stopAllBtn.visible ? stopAllBtn.implicitHeight : 0)

      PanelSectionHeader {
        id: workingTitle
        anchors.left: parent.left
        anchors.verticalCenter: parent.verticalCenter
        width: parent.width - (stopAllBtn.visible ? stopAllBtn.width + Style.space(8) : 0)
        text: {
          var n = card.widget.workingLanes.length > 0 ? card.widget.workingLanes.length : card.widget.runningCount
          return card.words.tn("card.working", n).arg(Commons.I18n.formatNumber(n))
        }
        foreground: card.ink
        elide: Text.ElideRight
      }
      PillButton {
        id: stopAllBtn
        visible: card.widget.workingLanes.length > 1 || (card.widget.workingLanes.length === 0 && card.widget.runningCount > 1)
        anchors.right: parent.right
        anchors.verticalCenter: parent.verticalCenter
        text: card.words.t("card.stop.all")
        onClicked: card.widget.stopAll()
      }
    }
    Column {
      visible: card.widget.workingLanes.length > 0
      width: parent.width
      spacing: 0

      Repeater {
        model: card.widget.workingLanes
        delegate: Item {
          id: workRow
          required property var modelData
          required property int index
          width: card.width
          height: Math.max(workBody.implicitHeight, workStopBtn.implicitHeight) + Style.space(8)

          HoverHandler { id: workHover }
          Rectangle {
            visible: workRow.index > 0
            anchors.top: parent.top
            anchors.left: parent.left
            anchors.right: parent.right
            height: 1
            color: Qt.alpha(card.ink, 0.08)
          }
          Rectangle {
            anchors.fill: parent
            radius: Style.cornerRadius
            color: workHover.hovered ? Style.hoverFill : "transparent"
          }
          MouseArea {
            anchors.fill: parent
            cursorShape: Qt.PointingHandCursor
            onClicked: card.widget.openLane(workRow.modelData.lane)
          }
          Plain {
            id: workDot
            anchors.left: parent.left
            anchors.leftMargin: Style.space(4)
            anchors.verticalCenter: parent.verticalCenter
            text: "●"
            font.pixelSize: Style.font.caption
            color: Commons.Color.warning
          }
          Column {
            id: workBody
            anchors.left: workDot.right
            anchors.leftMargin: Style.space(6)
            anchors.right: workStopBtn.left
            anchors.rightMargin: Style.space(8)
            anchors.verticalCenter: parent.verticalCenter
            spacing: Style.space(1)

            Plain {
              width: parent.width
              text: workRow.modelData.asked || workRow.modelData.lane
              font.pixelSize: Style.font.bodySmall
              font.bold: true
              opacity: 0.95
            }
            Plain {
              width: parent.width
              text: {
                var status = (workRow.modelData.doing || "") !== "" ? workRow.modelData.doing : card.words.t("doing.thinking")
                var q = Number(workRow.modelData.queued) || 0
                return q > 0 ? status + " · " + card.words.t("card.queued").arg(Commons.I18n.formatNumber(q)) : status
              }
              font.family: (workRow.modelData.doing || "") !== "" ? (Style.font.monoFamily || Style.font.family) : Style.font.family
              font.pixelSize: Style.font.caption
              opacity: (workRow.modelData.doing || "") !== "" ? 0.85 : card.faint
            }
          }
          PillButton {
            id: workStopBtn
            anchors.right: parent.right
            anchors.rightMargin: Style.space(4)
            anchors.verticalCenter: parent.verticalCenter
            text: card.words.t("card.stop")
            onClicked: card.widget.stopLane(workRow.modelData.lane)
          }
        }
      }
    }
    // Brief fallback while `ghost status --json` loads the per-lane list.
    Item {
      visible: card.widget.workingLanes.length === 0 && card.showRunningRow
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
  }

  // Hover-only: open threads (click opens that thread in ghost-bar; hover reveals 1-click Close).
  Column {
    visible: card.compact && card.widget.openLanes.length > 0
    width: parent.width
    spacing: Style.space(4)

    PanelSeparator {
      visible: card.widget.questionText !== "" || card.showWorkingSection
      foreground: card.ink
    }
    Item {
      width: parent.width
      height: Math.max(threadsTitle.implicitHeight, threadsNewBtn.implicitHeight)

      PanelSectionHeader {
        id: threadsTitle
        anchors.left: parent.left
        anchors.verticalCenter: parent.verticalCenter
        width: parent.width - threadsNewBtn.width - Style.space(8)
        text: card.words.tn("card.threads", card.widget.openLanes.length).arg(Commons.I18n.formatNumber(card.widget.openLanes.length))
        foreground: card.ink
        elide: Text.ElideRight
      }
      PillButton {
        id: threadsNewBtn
        anchors.right: parent.right
        anchors.verticalCenter: parent.verticalCenter
        text: card.words.t("card.new")
        onClicked: card.widget.newChat()
      }
    }
    Column {
      width: parent.width
      spacing: 0

      Repeater {
        model: card.widget.openLanes
        delegate: Item {
          id: threadRow
          required property var modelData
          required property int index
          readonly property bool urgent: threadRow.modelData.unread === true || threadRow.modelData.failed === true || threadRow.modelData.asking === true
          readonly property bool showActions: rowHover.hovered && threadRow.modelData.asking !== true
          width: card.width
          height: Math.max(threadBody.implicitHeight, threadActions.implicitHeight) + Style.space(8)

          HoverHandler { id: rowHover }
          Rectangle {
            visible: threadRow.index > 0
            anchors.top: parent.top
            anchors.left: parent.left
            anchors.right: parent.right
            height: 1
            color: Qt.alpha(card.ink, 0.08)
          }
          Rectangle {
            anchors.fill: parent
            radius: Style.cornerRadius
            color: rowHover.hovered ? Style.hoverFill : "transparent"
          }
          MouseArea {
            anchors.fill: parent
            cursorShape: Qt.PointingHandCursor
            onClicked: card.widget.openLane(threadRow.modelData.lane)
          }
          Plain {
            id: threadDot
            anchors.left: parent.left
            anchors.leftMargin: Style.space(4)
            anchors.verticalCenter: parent.verticalCenter
            text: threadRow.urgent ? "●" : "○"
            font.pixelSize: Style.font.caption
            color: threadRow.urgent ? Commons.Color.urgent : card.ink
            opacity: threadRow.urgent ? 1 : 0.45
          }
          Column {
            id: threadBody
            anchors.left: threadDot.right
            anchors.leftMargin: Style.space(6)
            anchors.right: threadRow.showActions ? threadActions.left : (threadAge.visible ? threadAge.left : parent.right)
            anchors.rightMargin: Style.space(6)
            anchors.verticalCenter: parent.verticalCenter
            spacing: Style.space(1)

            Plain {
              width: parent.width
              text: threadRow.modelData.title || threadRow.modelData.lane
              font.pixelSize: Style.font.bodySmall
              font.bold: threadRow.urgent
              opacity: threadRow.urgent ? 0.95 : 0.85
            }
            Plain {
              visible: (threadRow.modelData.preview || "") !== ""
              width: parent.width
              text: threadRow.modelData.preview || ""
              font.pixelSize: Style.font.caption
              color: threadRow.modelData.failed ? Commons.Color.urgent : card.ink
              opacity: threadRow.modelData.failed ? 0.95 : card.faint
            }
          }
          Plain {
            id: threadAge
            visible: !threadRow.showActions && (threadRow.modelData.ageText || "") !== ""
            anchors.right: parent.right
            anchors.rightMargin: Style.space(6)
            anchors.verticalCenter: parent.verticalCenter
            text: threadRow.modelData.ageText || ""
            font.pixelSize: Style.font.caption
            opacity: card.faint
          }
          Row {
            id: threadActions
            visible: threadRow.showActions
            anchors.right: parent.right
            anchors.rightMargin: Style.space(4)
            anchors.verticalCenter: parent.verticalCenter
            spacing: Style.space(4)

            PillButton {
              text: card.words.t("card.close")
              onClicked: card.widget.closeLane(threadRow.modelData.lane)
            }
          }
        }
      }
    }
  }

  // Pending update banner under its own divider when a newer `ghostd` binary is on disk.
  Column {
    visible: card.widget.restartNeeded
    width: parent.width
    spacing: Style.space(4)

    PanelSeparator { visible: !card.compact || card.widget.questionText !== "" || card.showWorkingSection || card.widget.openLanes.length > 0; foreground: card.ink }
    Item {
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
        PillButton {
          visible: card.widget.answering === ""
          text: card.words.t("card.setup")
          onClicked: { card.widget.runSetup(); card.picking = false }
        }
      }
      // Switchable subscription accounts and API-key providers (one click to switch independently of Omarchy terminals).
      Column {
        visible: card.widget.accounts.length > 0
        width: parent.width
        spacing: Style.space(2)

        Item {
          width: parent.width
          height: accountsHeader.implicitHeight

          Plain {
            id: accountsHeader
            anchors.left: parent.left
            anchors.verticalCenter: parent.verticalCenter
            text: card.words.t("card.model.accounts")
            font.pixelSize: Style.font.caption
            opacity: card.faint
          }
          Plain {
            anchors.right: parent.right
            anchors.verticalCenter: parent.verticalCenter
            text: card.words.t("card.model.addApi")
            font.pixelSize: Style.font.caption
            opacity: addApiMouse.containsMouse ? 1 : card.faint
            MouseArea {
              id: addApiMouse
              anchors.fill: parent
              anchors.margins: -Style.space(4)
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: { card.widget.addApiAccount(); card.picking = false }
            }
          }
        }
        Repeater {
          model: card.picking ? card.widget.accounts : []

          delegate: Rectangle {
            id: acctRow
            required property var modelData
            readonly property bool isChosen: card.widget.chosen === modelData.target || (card.widget.chosen === "" && modelData.active)
            readonly property bool canSwitch: modelData.available

            width: card.width
            height: card.rowHeight
            radius: Style.cornerRadius
            color: acctMouse.containsMouse ? Style.hoverFill : "transparent"
            border.width: 1
            border.color: Qt.alpha(card.ink, acctRow.isChosen ? 0.6 : 0.16)

            Plain {
              id: acctLabel
              anchors.left: parent.left
              anchors.leftMargin: Style.spacing.controlPaddingX
              anchors.right: acctStatus.left
              anchors.rightMargin: Style.space(6)
              anchors.verticalCenter: parent.verticalCenter
              text: acctRow.modelData.auth === "api"
                ? acctRow.modelData.label
                : card.runtimeLabel(acctRow.modelData.provider) + " · " + acctRow.modelData.label
              font.pixelSize: Style.font.bodySmall
              font.bold: acctRow.isChosen
              opacity: acctRow.modelData.available ? (acctRow.modelData.exhausted ? 0.55 : 1) : 0.45
            }
            Plain {
              id: acctStatus
              anchors.right: parent.right
              anchors.rightMargin: Style.spacing.controlPaddingX
              anchors.verticalCenter: parent.verticalCenter
              text: card.accountMeta(acctRow.modelData)
              font.pixelSize: Style.font.caption
              color: acctRow.modelData.exhausted ? Commons.Color.urgent : card.ink
              opacity: acctRow.modelData.exhausted ? 0.95 : card.faint
            }
            MouseArea {
              id: acctMouse
              anchors.fill: parent
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: {
                if (!acctRow.canSwitch && acctRow.modelData.auth === "sub") {
                  card.widget.signIn(acctRow.modelData.provider)
                } else {
                  card.widget.choose(acctRow.modelData.target)
                }
                card.picking = false
              }
            }
          }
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
              font.underline: signInMouse.enabled && signInMouse.containsMouse
              color: rtRow.modelData.exhausted ? Commons.Color.urgent : card.ink
              opacity: rtRow.modelData.exhausted || signInMouse.enabled ? 0.95 : card.faint
              MouseArea {
                id: signInMouse
                anchors.fill: parent
                anchors.margins: -Style.space(4)
                enabled: card.needsSignIn(rtRow.modelData) || card.needsLocalSetup(rtRow.modelData)
                hoverEnabled: true
                cursorShape: enabled ? Qt.PointingHandCursor : Qt.ArrowCursor
                onClicked: {
                  if (card.needsLocalSetup(rtRow.modelData)) card.widget.setupLocal()
                  else card.widget.signIn(rtRow.modelData.id)
                }
              }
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
        PillButton {
          visible: !card.widget.decisionIsLocal
          text: card.words.t("card.decision.setup")
          onClicked: { card.widget.setupDecisionLocal(); card.pickingDecision = false }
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
