const $ = (id) => document.getElementById(id);

function send(msg) {
  return new Promise((resolve, reject) => {
    chrome.runtime.sendMessage(msg, (resp) => {
      if (chrome.runtime.lastError) return reject(new Error(chrome.runtime.lastError.message));
      if (!resp) return reject(new Error("no response"));
      if (resp.ok === false) return reject(new Error(resp.error || "error"));
      resolve(resp.result);
    });
  });
}

async function loadSettings() {
  const s = await send({ type: "settings" });
  $("intercept").checked = !!s.intercept;
  $("sendCookies").checked = s.sendCookies !== false;
  $("sendReferer").checked = s.sendReferer !== false;
}

async function loadInfo() {
  try {
    const info = await send({ type: "info" });
    $("hostline").textContent = `native host ready · v${info.version}`;
    $("dir").value = info.download_dir;
  } catch (e) {
    $("hostline").textContent = `native host unavailable: ${e.message}`;
    $("hostline").classList.add("bad");
  }
}

$("saveDir").addEventListener("click", async () => {
  const dir = $("dir").value.trim();
  $("dirstatus").textContent = "saving…";
  $("dirstatus").classList.remove("bad", "good");
  try {
    const r = await send({ type: "setDir", dir });
    $("dirstatus").textContent = `saved: ${r.download_dir}`;
    $("dirstatus").classList.add("good");
  } catch (e) {
    $("dirstatus").textContent = `failed: ${e.message}`;
    $("dirstatus").classList.add("bad");
  }
});

$("saveSettings").addEventListener("click", async () => {
  $("setstatus").textContent = "saving…";
  $("setstatus").classList.remove("bad", "good");
  try {
    await send({
      type: "saveSettings",
      settings: {
        intercept: $("intercept").checked,
        sendCookies: $("sendCookies").checked,
        sendReferer: $("sendReferer").checked,
      },
    });
    $("setstatus").textContent = "saved ✔";
    $("setstatus").classList.add("good");
  } catch (e) {
    $("setstatus").textContent = `failed: ${e.message}`;
    $("setstatus").classList.add("bad");
  }
});

$("ping").addEventListener("click", async () => {
  $("dirstatus").textContent = "testing…";
  try {
    const info = await send({ type: "info" });
    $("dirstatus").textContent = `ok · v${info.version} · ${info.download_dir}`;
    $("dirstatus").classList.add("good");
  } catch (e) {
    $("dirstatus").textContent = `failed: ${e.message}`;
    $("dirstatus").classList.add("bad");
  }
});

loadSettings().catch(() => {});
loadInfo();
