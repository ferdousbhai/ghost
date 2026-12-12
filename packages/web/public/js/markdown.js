/**
 * A reply's markdown, built as DOM nodes so model text never reaches
 * `innerHTML`.
 */
const MAX_DEPTH = 16;

/** Scan one `[label](url)` starting at `start` in linear time (balanced single-level parens, no ReDoS). */
function scanLink(text, start) {
  if (text[start] !== "[") return null;
  let closeBracket = -1;
  for (let i = start + 1; i < text.length; i++) {
    if (text[i] === "[") return null;
    if (text[i] === "]") { closeBracket = i; break; }
  }
  if (closeBracket < 0 || text[closeBracket + 1] !== "(") return null;
  let depth = 0, end = -1;
  for (let i = closeBracket + 2; i < text.length; i++) {
    const ch = text[i];
    if (/\s/.test(ch)) return null;
    if (ch === "(") {
      depth++;
      if (depth > 8) return null;
    } else if (ch === ")") {
      if (depth === 0) { end = i; break; }
      depth--;
    }
  }
  if (end <= closeBracket + 2) return null;
  return {
    label: text.slice(start + 1, closeBracket),
    href: text.slice(closeBracket + 2, end),
    end: end + 1,
  };
}

export function renderMarkdown(source, doc = document, depth = 0) {
  const out = doc.createDocumentFragment();
  const el = (tag, ...kids) => {
    const node = doc.createElement(tag);
    node.append(...kids);
    return node;
  };
  if (depth >= MAX_DEPTH) {
    out.append(el("p", String(source || "")));
    return out;
  }
  const inline = (text, inLink = false, inlineDepth = 0) => {
    if (inlineDepth >= MAX_DEPTH) return [text];
    const parts = [];
    const token =
      /\*\*([\s\S]+?)\*\*|(?<![\w*])\*(?!\s)([^*]+?)\*(?![\w*])|(?<!\w)_(?!\s)([^_]+?)_(?!\w)|(https?:\/\/[^\s<>()]*[^\s<>().,;:!?'"])/g;
    // Scan inline code spans and links in linear time (avoids quadratic/exponential backtracking).
    const emitFormatting = (segment) => {
      token.lastIndex = 0;
      let last = 0;
      for (let m = token.exec(segment); m; m = token.exec(segment)) {
        if (m.index > last) parts.push(segment.slice(last, m.index));
        last = m.index + m[0].length;
        if (m[1]) parts.push(el("strong", ...inline(m[1], inLink, inlineDepth + 1)));
        else if (m[4]) {
          if (inLink) {
            parts.push(m[0]);
            continue;
          }
          const a = el("a", m[4]);
          a.setAttribute("href", m[4]);
          a.setAttribute("target", "_blank");
          a.setAttribute("rel", "noopener noreferrer");
          parts.push(a);
        } else parts.push(el("em", ...inline(m[2] ?? m[3] ?? "", inLink, inlineDepth + 1)));
      }
      if (last < segment.length) parts.push(segment.slice(last));
    };
    const emitPlain = (segment) => {
      let pos = 0;
      while (pos < segment.length) {
        const open = segment.indexOf("[", pos);
        if (open < 0) {
          emitFormatting(segment.slice(pos));
          break;
        }
        const link = scanLink(segment, open);
        if (!link) {
          emitFormatting(segment.slice(pos, open + 1));
          pos = open + 1;
          continue;
        }
        if (open > pos) emitFormatting(segment.slice(pos, open));
        const raw = segment.slice(open, link.end);
        // A document on the ghost's machine cannot be opened from here: its name is said, and no more.
        if (/^file:/i.test(link.href)) {
          parts.push(el("strong", ...inline(link.label, inLink, inlineDepth + 1)));
        } else if (inLink || !/^(https?:\/\/|mailto:)/i.test(link.href)) {
          parts.push(raw);
        } else {
          const a = el("a", ...inline(link.label, true, inlineDepth + 1));
          a.setAttribute("href", link.href);
          a.setAttribute("target", "_blank");
          a.setAttribute("rel", "noopener noreferrer");
          parts.push(a);
        }
        pos = link.end;
      }
    };
    let pos = 0;
    while (pos < text.length) {
      const tick = text.indexOf("`", pos);
      if (tick < 0) {
        emitPlain(text.slice(pos));
        break;
      }
      let end = tick;
      while (text[end] === "`") end++;
      const delim = text.slice(tick, end);
      let close = text.indexOf(delim, end);
      while (close >= 0 && (text[close - 1] === "`" || text[close + delim.length] === "`")) {
        close = text.indexOf(delim, close + 1);
      }
      if (close < 0) {
        emitPlain(text.slice(pos, end));
        pos = end;
      } else {
        if (tick > pos) emitPlain(text.slice(pos, tick));
        parts.push(el("code", text.slice(end, close).trim()));
        pos = close + delim.length;
      }
    }
    return parts;
  };
  const lines = source.replace(/\r\n?/g, "\n").split("\n");
  const at = (n) => lines[n] ?? "";
  const isHr = (line) => /^\s*([-*_])(\s*\1){2,}\s*$/.test(line);
  const isTable = (n) => at(n).includes("|") && /^\s*\|?\s*:?-+:?\s*(\|\s*:?-+:?\s*)*\|?\s*$/.test(at(n + 1));
  const cells = (row) =>
    row
      .trim()
      .replace(/^\||\|$/g, "")
      .split("|")
      .map((cell) => cell.trim());
  let i = 0;
  while (i < lines.length) {
    const line = at(i);
    // A fence closes only on a line with at least as many of the same fence chars and trailing whitespace alone.
    const fence = /^\s*(`{3,}|~{3,})/.exec(line);
    if (fence) {
      const ch = fence[1][0], minLen = fence[1].length;
      const closeFence = new RegExp(`^\\s*${ch === "~" ? "~" : "`"}{${minLen},}\\s*$`);
      const body = [];
      for (i++; i < lines.length && !closeFence.test(at(i)); i++) body.push(at(i));
      i++;
      // The lines a document gained and lost, each marked as which.
      if (/^\s*`+diff\s*$/.test(line)) {
        const code = el("code");
        body.forEach((text, at) => {
          const span = el("span", text + (at < body.length - 1 ? "\n" : ""));
          if (text.startsWith("+")) span.className = "added";
          else if (text.startsWith("-")) span.className = "removed";
          code.append(span);
        });
        const pre = el("pre", code);
        pre.className = "diff";
        out.append(pre);
        continue;
      }
      out.append(el("pre", el("code", body.join("\n"))));
      continue;
    }
    if (!line.trim()) {
      i++;
      continue;
    }
    const heading = /^(#{1,6})\s+(.*)$/.exec(line);
    if (heading) {
      out.append(el(`h${heading[1]?.length}`, ...inline(heading[2] ?? "")));
      i++;
      continue;
    }
    if (isHr(line)) {
      out.append(el("hr"));
      i++;
      continue;
    }
    if (isTable(i)) {
      const table = el("table", el("thead", el("tr", ...cells(line).map((c) => el("th", ...inline(c))))));
      const body = el("tbody");
      for (i += 2; i < lines.length && at(i).includes("|") && at(i).trim(); i++) {
        body.append(el("tr", ...cells(at(i)).map((c) => el("td", ...inline(c)))));
      }
      table.append(body);
      out.append(table);
      continue;
    }
    const ordered = /^\s*(\d+)[.)]\s+/, unordered = /^\s*[-*+]\s+/;
    if (ordered.test(line) || unordered.test(line)) {
      const isOrdered = ordered.test(line);
      const item = isOrdered ? ordered : unordered;
      const list = el(isOrdered ? "ol" : "ul");
      const start = isOrdered ? ordered.exec(line) : null;
      if (start?.[1] && start[1] !== "1") list.setAttribute("start", start[1]);
      while (i < lines.length && item.test(at(i))) {
        const text = [at(i).replace(item, "")];
        for (i++; i < lines.length && /^\s+\S/.test(at(i)) && !ordered.test(at(i)) && !unordered.test(at(i)); i++) text.push(at(i).trim());
        list.append(el("li", ...inline(text.join("\n"))));
      }
      out.append(list);
      continue;
    }
    if (/^\s*>/.test(line)) {
      const quote = [];
      for (; i < lines.length && /^\s*>/.test(at(i)); i++) quote.push(at(i).replace(/^\s*>\s?/, ""));
      out.append(el("blockquote", renderMarkdown(quote.join("\n"), doc, depth + 1)));
      continue;
    }
    const para = [line];
    for (i++; i < lines.length && at(i).trim() && !/^(\s*(```|~~~|>)|#{1,6}\s)/.test(at(i)) && !ordered.test(at(i)) && !unordered.test(at(i)) && !isHr(at(i)) && !isTable(i); i++) {
      para.push(at(i));
    }
    out.append(el("p", ...inline(para.join("\n"))));
  }
  return out;
}
