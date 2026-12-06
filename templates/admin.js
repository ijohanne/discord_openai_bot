document.addEventListener("submit", (event) => {
  const button = event.submitter;
  if (!button?.dataset.pending) return;
  if (button.getAttribute("aria-disabled") === "true") {
    event.preventDefault();
    return;
  }
  button.dataset.readyLabel = button.textContent;
  button.textContent = button.dataset.pending;
  button.setAttribute("aria-disabled", "true");
  button.form.querySelector("[role=status]").textContent = button.dataset.pending;
});

window.addEventListener("pageshow", () => {
  for (const button of document.querySelectorAll("button[data-ready-label]")) {
    button.textContent = button.dataset.readyLabel;
    button.removeAttribute("aria-disabled");
    delete button.dataset.readyLabel;
    button.form.querySelector("[role=status]").textContent = "";
  }
});


const oauthSignIn = document.getElementById("oauth-sign-in");
if (oauthSignIn) {
  window.location.replace(oauthSignIn.href);
}

async function discordData(path, signal) {
  const response = await fetch(`/discord/${path}`, { signal });
  const body = await response.json().catch(() => null);
  if (!response.ok || !body) {
    throw new Error(body?.error || "Could not load Discord. Try again.");
  }
  return body;
}

let serverRequest;
const memberNames = new Map();
let nameLookups = Promise.resolve();

function savedMemberName(id) {
  if (!memberNames.has(id)) {
    const lookup = nameLookups.then(() => discordData(`users/${id}`))
      .then((user) => user.name).catch(() => null);
    memberNames.set(id, lookup);
    nameLookups = lookup;
  }
  return memberNames.get(id);
}

function setOptions(select, placeholder, entries = []) {
  select.replaceChildren(new Option(placeholder, ""),
    ...entries.map((entry) => new Option(entry.name, entry.id)));
  select.disabled = entries.length === 0;
}

function setupPicker(picker, onServerChange) {
  const server = picker.querySelector("[data-server]");
  const status = picker.querySelector("[data-picker-status]");
  const retry = picker.querySelector("[data-picker-retry]");
  let started = false;

  const loadServers = async () => {
    retry.hidden = true;
    setOptions(server, "Loading servers…");
    status.textContent = "Fetching servers from Discord…";
    try {
      serverRequest ||= discordData("servers").catch((error) => {
        serverRequest = undefined;
        throw error;
      });
      const entries = await serverRequest;
      setOptions(server, "Choose a server", entries);
      status.textContent = entries.length ? "" : "The bot has not joined a Discord server.";
      if (entries.length === 1) {
        server.value = entries[0].id;
        onServerChange(server.value);
      }
    } catch (error) {
      status.textContent = error.message;
      retry.hidden = false;
      retry.onclick = loadServers;
    }
  };

  picker.hidden = false;
  server.addEventListener("change", () => onServerChange(server.value));
  const details = picker.closest("details");
  const start = () => {
    if (started || (details && !details.open)) return;
    started = true;
    loadServers();
  };
  details?.addEventListener("toggle", start);
  start();
  return { server, status, retry };
}

for (const form of document.querySelectorAll("[data-channel-picker]")) {
  const channel = form.elements.channel;
  const submit = form.querySelector("[value=add_from_discord]");
  let request;
  const loadChannels = async (server) => {
    request?.abort();
    submit.disabled = true;
    retry.hidden = true;
    setOptions(channel, server ? "Loading channels…" : "Choose a server first");
    status.textContent = server ? "Fetching channels from Discord…" : "";
    if (!server) return;
    request = new AbortController();
    const { signal } = request;
    try {
      const entries = await discordData(`servers/${server}/channels`, signal);
      if (signal.aborted) return;
      setOptions(channel, "Choose a channel", entries);
      status.textContent = entries.length ? "" : "The bot cannot see any text or announcement channels here.";
    } catch (error) {
      if (signal.aborted) return;
      setOptions(channel, "Channels unavailable");
      status.textContent = error.message;
      retry.hidden = false;
      retry.onclick = () => loadChannels(server);
    }
  };
  setOptions(channel, "Choose a server first");
  const { status, retry } = setupPicker(form, loadChannels);
  channel.addEventListener("change", () => { submit.disabled = !channel.value; });
}

function memberRow(name, action, handleClick) {
  const row = document.createElement("li");
  const label = document.createElement("span");
  label.textContent = name;
  const button = document.createElement("button");
  button.type = "button";
  button.textContent = action;
  button.setAttribute("aria-label", `${action} ${name}`);
  button.addEventListener("click", handleClick);
  row.append(label, button);
  return row;
}

for (const catalog of document.querySelectorAll("[data-tool-catalog]")) {
  const search = catalog.querySelector("[data-tool-search]");
  const input = catalog.querySelector("[data-tool-query]");
  const status = catalog.querySelector("[data-tool-count]");
  const rows = [...catalog.querySelectorAll("[data-tool-name]")];
  search.hidden = false;
  input.addEventListener("input", () => {
    const term = input.value.trim().toLowerCase();
    let visible = 0;
    for (const row of rows) {
      row.hidden = !row.dataset.toolName.toLowerCase().includes(term);
      if (!row.hidden) visible += 1;
    }
    status.textContent = !term ? "" : visible ? `${visible} of ${rows.length} tools` : "No matching tools";
  });
}

for (const form of document.querySelectorAll("[data-policy-import]")) {
  const input = form.querySelector("[data-policy-file]");
  const status = form.querySelector("[data-policy-status]");
  const button = form.querySelector("button");
  input.hidden = false;
  form.querySelector("[data-policy-file-label]").hidden = false;
  input.addEventListener("change", async () => {
    const file = input.files[0];
    if (!file) {
      button.disabled = false;
      status.textContent = "";
      return;
    }
    if (file.size > 1024 * 1024) {
      status.textContent = "Choose a JSON file of up to 1 MiB.";
      button.disabled = false;
      return;
    }
    button.disabled = true;
    status.textContent = "Reading file…";
    try {
      const contents = await file.text();
      if (input.files[0] !== file) return;
      form.elements.policy.value = contents;
      status.textContent = "File loaded. Review the policy before replacing saved tool access.";
    } catch {
      if (input.files[0] === file) {
        status.textContent = "Could not read the file. Paste the JSON or choose it again.";
      }
    } finally {
      if (input.files[0] === file) button.disabled = false;
    }
  });
}

for (const picker of document.querySelectorAll("[data-member-picker]")) {
  const input = picker.querySelector("[data-member-search]");
  const results = picker.querySelector("[data-member-results]");
  const selected = picker.querySelector("[data-member-selected]");
  const selectedLabel = picker.querySelector("[data-member-label]");
  const ids = picker.closest("form").elements.members;
  const details = picker.closest("details");
  const names = new Map();
  let matches = [];
  let request;
  let timer;

  function updateMembers() {
    const members = new Set(ids.value.split(/[,\s]+/).filter(Boolean));
    const apply = (id, add) => {
      if (add) members.add(id);
      else members.delete(id);
      ids.value = [...members].join("\n");
      updateMembers();
      input.focus();
    };
    selected.replaceChildren(...[...members].map((id) => {
      const row = memberRow(names.get(id) || id, "Remove", () => apply(id, false));
      if (!names.has(id) && (!details || details.open) && /^[0-9]{1,20}$/.test(id)) {
        savedMemberName(id).then((name) => {
          if (!name || names.has(id)) return;
          row.firstElementChild.textContent = name;
          row.lastElementChild.setAttribute("aria-label", `Remove ${name}`);
        });
      }
      return row;
    }));
    results.replaceChildren(...matches.filter(({ id }) => !members.has(id)).map(({ id, name }) =>
      memberRow(name, "Add", () => apply(id, true))));
    selectedLabel.hidden = selected.hidden = !selected.childElementCount;
    results.hidden = !results.childElementCount;
    if (matches.length) {
      status.textContent = results.hidden ? "Matching members are already in the group." : "";
    }
  }

  const search = async () => {
    clearTimeout(timer);
    request?.abort();
    matches = [];
    updateMembers();
    retry.hidden = true;
    status.textContent = "";
    const query = input.value.trim();
    if (!query || !server.value) return;
    request = new AbortController();
    const { signal } = request;
    status.textContent = "Searching Discord…";
    try {
      const entries = await discordData(`servers/${server.value}/members?${new URLSearchParams({ query })}`, signal);
      if (signal.aborted) return;
      matches = entries;
      for (const { id, name } of matches) names.set(id, name);
      status.textContent = matches.length ? "" : "No matching members.";
      updateMembers();
    } catch (error) {
      if (signal.aborted) return;
      status.textContent = error.message;
      retry.hidden = false;
      retry.onclick = search;
    }
  };

  const { server, status, retry } = setupPicker(picker, (guild) => {
    input.disabled = !guild;
    search();
  });
  input.addEventListener("input", () => {
    request?.abort();
    clearTimeout(timer);
    matches = [];
    updateMembers();
    status.textContent = "";
    timer = setTimeout(search, 300);
  });
  input.addEventListener("keydown", (event) => {
    if (event.key === "Enter") {
      event.preventDefault();
      search();
    }
  });
  ids.addEventListener("input", updateMembers);
  details?.addEventListener("toggle", () => {
    if (details.open) updateMembers();
  });
  updateMembers();
}
