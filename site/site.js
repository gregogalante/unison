(() => {
  const repo = "gregogalante/unison";
  const it = document.documentElement.lang === "it";
  const box = document.getElementById("downloads");
  const status = document.getElementById("dl-status");
  if (!box) return;
  const kinds = [
    { re: /arm64\.dmg$/i, name: it ? "macOS · Apple silicon" : "macOS · Apple silicon" },
    { re: /x64\.dmg$/i, name: it ? "macOS · Intel" : "macOS · Intel" },
  ];
  const mb = (n) => (n / 1048576).toFixed(1) + " MB";
  fetch(`https://api.github.com/repos/${repo}/releases/latest`)
    .then((r) => (r.ok ? r.json() : Promise.reject()))
    .then((rel) => {
      const rows = kinds
        .map((k) => ({ k, a: (rel.assets || []).find((a) => k.re.test(a.name)) }))
        .filter((x) => x.a);
      if (!rows.length) return Promise.reject();
      box.innerHTML = rows
        .map(({ k, a }) => `<a href="${a.browser_download_url}"><span>${k.name}</span><small>${a.name} · ${mb(a.size)}</small></a>`)
        .join("");
      if (status) status.textContent = (it ? "Ultima versione: " : "Latest version: ") + rel.tag_name;
    })
    .catch(() => {
      box.innerHTML = `<a href="https://github.com/${repo}/releases/latest"><span>${it ? "Vai alle release su GitHub" : "Open the releases on GitHub"}</span><small>github.com/${repo}</small></a>`;
    });
})();
