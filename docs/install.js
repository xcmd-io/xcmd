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
