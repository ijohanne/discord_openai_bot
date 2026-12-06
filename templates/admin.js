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
