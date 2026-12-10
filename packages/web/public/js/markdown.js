/**
 * A reply's markdown, built as DOM nodes so model text never reaches
 * `innerHTML`.
 */
export function renderMarkdown(source, doc = document) {
  const out = doc.createDocumentFragment();
  const el = (tag, ...kids) => {
    const node = doc.createElement(tag);
    node.append(...kids);
    return node;
  };
  const inline = (text, inLink = false) => {
    const parts = [];
    const token =
      /\*\*([\s\S]+?)\*\*|\[([^\]]+)\]\(((?:[^()\s]+|\([^()\s]*\))+)\)|(?<![\w*])\*(?!\s)([^*]+?)\*(?![\w*])|(?<!\w)_(?!\s)([^_]+?)_(?!\w)|(https?:\/\/[^\s<>()]*[^\s<>().,;:!?'"])/g;
    // Scan inline code spans first in linear time (avoids quadratic backtracking on unclosed backticks).
    const emitPlain = (segment) => {
      token.lastIndex = 0;
      let last = 0;
      for (let m = token.exec(segment); m; m = token.exec(segment)) {
        if (m.index > last) parts.push(segment.slice(last, m.index));
        last = m.index + m[0].length;
        if (m[1]) parts.push(el("strong", ...inline(m[1], inLink)));
        else if (m[2] !== undefined || m[6]) {
          const href = m[3] ?? m[6] ?? "";
          // A document on the ghost's machine cannot be opened from here: its name is said, and no more.
          if (/^file:/i.test(href) && m[2] !== undefined) {
            parts.push(el("strong", ...inline(m[2], inLink)));
            continue;
          }
          if (inLink || !/^(https?:|mailto:)/i.test(href)) {
            parts.push(m[0]);
            continue;
          }
          const a = el("a", ...(m[6] ? [m[6]] : inline(m[2] ?? "", true)));
          a.setAttribute("href", href);
          a.setAttribute("target", "_blank");
          a.setAttribute("rel", "noopener noreferrer");
          parts.push(a);
        } else parts.push(el("em", ...inline(m[4] ?? m[5] ?? "", inLink)));
      }
      if (last < segment.length) parts.push(segment.slice(last));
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
      out.append(el("blockquote", renderMarkdown(quote.join("\n"), doc)));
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
