(() => {
  const platform = (navigator.userAgentData?.platform || navigator.platform || "").toLowerCase();
  const agent = navigator.userAgent.toLowerCase();
  if (/android|iphone|ipad|ipod|cros/.test(agent) ||
      (platform === "macintel" && navigator.maxTouchPoints > 1)) return;

  let os;
  if (platform.includes("win")) os = "windows";
  else if (platform.includes("mac")) os = "macos";
  else if (platform.includes("linux")) os = "linux";

  const selected = document.querySelector('input[name="install-platform"]:checked');
  const detected = os && document.getElementById(`install-${os}`);
  if (!selected && detected) detected.checked = true;
})();

document.querySelectorAll(".copy-command").forEach((command) => {
  const button = command.querySelector(".copy-button");
  const status = command.querySelector(".copy-status");
  const code = command.querySelector("code");
  let reset;
  button.hidden = false;
  button.addEventListener("click", async () => {
    clearTimeout(reset);
    try {
      await navigator.clipboard.writeText(code.textContent);
      button.textContent = "Copied!";
      status.textContent = "Install command copied to clipboard.";
    } catch {
      button.textContent = "Copy failed";
      status.textContent = "Copy failed. Select and copy the command manually.";
    }
    reset = setTimeout(() => {
      button.textContent = "Copy";
      status.textContent = "";
    }, 2500);
  });
});
