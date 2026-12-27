/** A textarea with coloured text painted behind it. */

const WORDS = new Set(
  ("select from where group by order limit offset having join left inner outer cross on using as and or not in like between is null " +
    "case when then else end distinct with union all over partition asc desc nulls first last filter interval date timestamp cast " +
    "true false explain version of extract").split(" "),
);

const TOKEN = /(--[^\n]*|\/\*[\s\S]*?\*\/)|('(?:[^']|'')*'?)|("(?:[^"]|"")*"?)|(\b\d[\d_.]*\b)|([A-Za-z_]\w*)|([\s\S])/g;

export function paint(sql: string, target: HTMLElement) {
  const out: Node[] = [];
  for (const m of sql.matchAll(TOKEN)) {
    const kind = m[1] ? "c" : m[2] ? "s" : m[4] ? "n" : m[5] && WORDS.has(m[5].toLowerCase()) ? "k" : "";
    if (!kind) out.push(document.createTextNode(m[0]));
    else {
      const span = document.createElement("span");
      span.className = kind;
      span.textContent = m[0];
      out.push(span);
    }
  }
  // A final newline needs something after it to take up space.
  target.replaceChildren(...out, document.createTextNode("\n"));
}

export function attach(area: HTMLTextAreaElement, target: HTMLElement, submit: () => void) {
  const update = () => {
    paint(area.value, target);
    area.style.height = "auto";
    area.style.height = `${area.scrollHeight}px`;
  };
  area.addEventListener("input", update);
  area.addEventListener("scroll", () => (target.scrollLeft = area.scrollLeft));
  area.addEventListener("keydown", (e) => {
    if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) {
      e.preventDefault();
      submit();
    }
  });
  document.fonts.ready.then(update);
  addEventListener("resize", update);
  return (sql: string) => {
    area.value = sql;
    update();
  };
}
