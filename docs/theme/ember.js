// Small touches for the ember theme. The site works without this file.
// 1. Colours the experiment number ("E1") of each sidebar entry.
// 2. Removes the theme picker, since the site has one theme.
(function () {
  "use strict";

  function markExperimentNumbers() {
    var links = document.querySelectorAll("#mdbook-sidebar .chapter li a");
    for (var i = 0; i < links.length; i++) {
      var a = links[i];
      if (a.querySelector(".eid")) continue;
      var m = /^(E\d+):\s*(.+)$/.exec(a.textContent.trim());
      if (!m) continue;
      var num = document.createElement("span");
      num.className = "eid";
      num.textContent = m[1];
      a.textContent = "";
      a.appendChild(num);
      a.appendChild(document.createTextNode(m[2]));
    }
  }

  function removeThemePicker() {
    ["mdbook-theme-toggle", "mdbook-theme-list"].forEach(function (id) {
      var el = document.getElementById(id);
      if (el) el.remove();
    });
  }

  function run() {
    removeThemePicker();
    markExperimentNumbers();
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", run);
  } else {
    run();
  }
  // The sidebar is filled in by mdBook's own script; run once more when it is ready.
  if (window.customElements && customElements.whenDefined) {
    customElements.whenDefined("mdbook-sidebar-scrollbox").then(function () {
      setTimeout(markExperimentNumbers, 0);
    });
  }
})();
