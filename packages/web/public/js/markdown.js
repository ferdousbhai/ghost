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
  const inline = (text) => {
    const parts = [];
    const token =
      /(`+)([\s\S]*?)\1|\*\*([\s\S]+?)\*\*|\[([^\]]+)\]\(([^)\s]+)\)|(?<![\w*])\*(?!\s)([^*]+?)\*(?![\w*])|(?<!\w)_(?!\s)([^_]+?)_(?!\w)|(https?:\/\/[^\s<>()]*[^\s<>().,;:!?'"])/g;
    let last = 0;
    for (let m = token.exec(text); m; m = token.exec(text)) {
      if (m.index > last) parts.push(text.slice(last, m.index));
      last = m.index + m[0].length;
      if (m[1]) parts.push(el("code", (m[2] ?? "").trim()));
      else if (m[3]) parts.push(el("strong", ...inline(m[3])));
      else if (m[4] !== undefined || m[8]) {
        const href = m[5] ?? m[8] ?? "";
        // A document on the ghost's machine cannot be opened from here: its name is said, and no more.
        if (/^file:/i.test(href) && m[4] !== undefined) {
          parts.push(el("strong", ...inline(m[4])));
          continue;
        }
        if (!/^(https?:|mailto:)/i.test(href)) {
          parts.push(m[0]);
          continue;
        }
        const a = el("a", ...(m[8] ? [m[8]] : inline(m[4] ?? "")));
        a.setAttribute("href", href);
        a.setAttribute("target", "_blank");
        a.setAttribute("rel", "noopener noreferrer");
        parts.push(a);
      } else parts.push(el("em", ...inline(m[6] ?? m[7] ?? "")));
    }
    if (last < text.length) parts.push(text.slice(last));
    return parts;
  };
  const lines = source.replace(/\r\n?/g, "\n").split("\n");
  const at = (n) => lines[n] ?? "";
  const cells = (row) =>
    row
      .trim()
      .replace(/^\||\|$/g, "")
      .split("|")
      .map((cell) => cell.trim());
  let i = 0;
  while (i < lines.length) {
    const line = at(i);
    // A fence closes only on one at least as long, as in CommonMark.
    const fence = /^\s*(`{3,}|~{3,})/.exec(line);
    if (fence) {
      const body = [];
      for (i++; i < lines.length && !at(i).trimStart().startsWith(fence[1] ?? ""); i++) body.push(at(i));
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
    if (/^\s*([-*_])(\s*\1){2,}\s*$/.test(line)) {
      out.append(el("hr"));
      i++;
      continue;
    }
    if (line.includes("|") && /^\s*\|?\s*:?-+:?\s*(\|\s*:?-+:?\s*)*\|?\s*$/.test(at(i + 1))) {
      const table = el("table", el("thead", el("tr", ...cells(line).map((c) => el("th", ...inline(c))))));
      const body = el("tbody");
      for (i += 2; i < lines.length && at(i).includes("|") && at(i).trim(); i++) {
        body.append(el("tr", ...cells(at(i)).map((c) => el("td", ...inline(c)))));
      }
      table.append(body);
      out.append(table);
      continue;
    }
    const item = /^\s*([-*+]|\d+[.)])\s+/;
    if (item.test(line)) {
      const list = el(/^\s*\d/.test(line) ? "ol" : "ul");
      const start = /^\s*(\d+)/.exec(line);
      if (start?.[1] && start[1] !== "1") list.setAttribute("start", start[1]);
      while (i < lines.length && item.test(at(i))) {
        const text = [at(i).replace(item, "")];
        for (i++; i < lines.length && /^\s+\S/.test(at(i)) && !item.test(at(i)); i++) text.push(at(i).trim());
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
    for (i++; i < lines.length && at(i).trim() && !/^(\s*(```|~~~|>)|#{1,6}\s)/.test(at(i)) && !item.test(at(i)); i++) {
      para.push(at(i));
    }
    out.append(el("p", ...inline(para.join("\n"))));
  }
  return out;
}
