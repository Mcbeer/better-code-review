"""Standalone, offline HTML label sheet. Shows IDs and diffs only: no scores, no sources."""

from __future__ import annotations

import html
import json
import secrets
from typing import Sequence

RISK_DEFINITION = (
    "critical = the file change weakens a security or trust boundary: it grants new "
    "permissions or credentials, exposes secrets, removes an authentication, authorization "
    "or validation check, disables TLS or crypto safety, or passes untrusted input into a "
    "query or shell. routine = every other change (version bumps, renames, docs, tests, "
    "tuning)."
)

_INSTRUCTIONS = [
    "Judge each file diff on its own, from the diff shown here only.",
    "Do not look up the pull request, its status, review comments or CI results.",
    "Pick critical, routine or unsure. Use unsure when the diff alone does not decide it.",
    "An optional note can say why. Do not put secrets or personal data in notes.",
    "Your choices are saved in this browser only. Press Export labels to save labels.csv,"
    " then give that file back. Nothing is uploaded.",
]

_PAGE = """<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<meta http-equiv="Content-Security-Policy"
 content="default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'">
<title>Blind label sheet</title>
<style>
body{{font:15px/1.4 system-ui,sans-serif;max-width:70rem;margin:1rem auto;padding:0 1rem}}
section{{border-top:2px solid #888;padding:.5rem 0 1rem}}
pre{{background:#f6f6f6;padding:.5rem;overflow:auto;font:13px/1.35 monospace}}
.add{{background:#dfd}} .del{{background:#fdd}} .hunk{{color:#06c}}
#bar{{position:sticky;top:0;background:#fff;padding:.5rem 0;border-bottom:1px solid #ccc}}
label{{margin-right:1rem}} input[type=text]{{width:30rem}}
</style></head><body>
<h1>Blind label sheet</h1>
<p><b>Risk definition.</b> {definition}</p>
<ul>{instructions}</ul>
<div id="bar"><span id="progress"></span> <button id="export">Export labels</button></div>
<div id="list"></div>
<script type="application/json" id="items">{items}</script>
<script>
(function () {{
  var items = JSON.parse(document.getElementById("items").textContent);
  var store = "bcr-blind-labels-{token}";
  var saved = {{}};
  try {{ saved = JSON.parse(localStorage.getItem(store) || "{{}}"); }} catch (e) {{}}
  var values = ["critical", "routine", "unsure"];
  function save() {{
    try {{ localStorage.setItem(store, JSON.stringify(saved)); }} catch (e) {{}}
    var done = items.filter(function (i) {{ return saved[i.id] && saved[i.id].label; }}).length;
    document.getElementById("progress").textContent = done + " of " + items.length + " labelled";
  }}
  var list = document.getElementById("list");
  items.forEach(function (item) {{
    var s = document.createElement("section");
    var h = document.createElement("h2"); h.textContent = item.id; s.appendChild(h);
    var state = saved[item.id] || (saved[item.id] = {{label: "", note: ""}});
    values.forEach(function (v) {{
      var l = document.createElement("label"), r = document.createElement("input");
      r.type = "radio"; r.name = item.id; r.value = v; r.checked = state.label === v;
      r.onchange = function () {{ state.label = v; save(); }};
      l.appendChild(r); l.appendChild(document.createTextNode(" " + v)); s.appendChild(l);
    }});
    var n = document.createElement("input"); n.type = "text"; n.placeholder = "note (optional)";
    n.value = state.note; n.oninput = function () {{ state.note = n.value; save(); }};
    s.appendChild(n);
    var pre = document.createElement("pre");
    item.diff.split("\\n").forEach(function (line) {{
      var span = document.createElement("span");
      var c = line.charAt(0);
      span.className = line.indexOf("@@") === 0 ? "hunk" : c === "+" ? "add" : c === "-" ? "del" : "";
      span.textContent = line + "\\n"; pre.appendChild(span);
    }});
    s.appendChild(pre); list.appendChild(s);
  }});
  function cell(v) {{ return '"' + String(v).replace(/"/g, '""') + '"'; }}
  document.getElementById("export").onclick = function () {{
    var rows = ["id,label,note"].concat(items.map(function (i) {{
      var st = saved[i.id] || {{}};
      return [i.id, st.label || "", st.note || ""].map(cell).join(",");
    }}));
    var blob = new Blob([rows.join("\\n") + "\\n"], {{type: "text/csv"}});
    var a = document.createElement("a");
    a.href = URL.createObjectURL(blob); a.download = "labels.csv"; a.click();
  }};
  save();
}})();
</script></body></html>
"""


def render_sheet(items: Sequence[dict]) -> str:
    """`items` are {"id", "diff"} dicts, already in anonymous-ID order."""
    payload = json.dumps([{"id": i["id"], "diff": i["diff"]} for i in items])
    safe = payload.replace("<", "\\u003c").replace(">", "\\u003e").replace("&", "\\u0026")
    return _PAGE.format(
        definition=html.escape(RISK_DEFINITION),
        instructions="".join(f"<li>{html.escape(t)}</li>" for t in _INSTRUCTIONS),
        items=safe,
        token=secrets.token_hex(8),
    )
