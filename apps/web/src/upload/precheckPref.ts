// "Skip files that match by name, size and date": kept in this browser only, like the slideshow settings (localStorage may be
// missing or throw: a private window, blocked site data). On unless the person turned it off.
export const PRECHECK_KEY = "cyanotype.upload.skipKnown";

export function loadSkipKnown(): boolean {
  try {
    return localStorage.getItem(PRECHECK_KEY) !== "off";
  } catch {
    return true;
  }
}

export function saveSkipKnown(on: boolean): void {
  try {
    localStorage.setItem(PRECHECK_KEY, on ? "on" : "off");
  } catch {
    // not kept: the switch still works until the page is closed
  }
}
