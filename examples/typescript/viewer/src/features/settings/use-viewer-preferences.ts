import { useLayoutEffect, useState, useSyncExternalStore } from "react";
import { browserStorageIfAvailable } from "@/lib/browser-storage.js";
import {
  defaultViewerPreferences,
  readViewerPreferencesOrDefault,
  type ViewerColorScheme,
  type ViewerPreferences,
  writeViewerPreferencesIfAvailable,
} from "./preferences.js";

function browserPreferences(): ViewerPreferences {
  const storage = browserStorageIfAvailable("localStorage");
  return storage === null
    ? defaultViewerPreferences()
    : readViewerPreferencesOrDefault(storage);
}

const darkModeQuery = "(prefers-color-scheme: dark)";

function subscribeToSystemTheme(onChange: () => void): () => void {
  const systemTheme = window.matchMedia(darkModeQuery);
  systemTheme.addEventListener("change", onChange);
  return () => systemTheme.removeEventListener("change", onChange);
}

function readSystemColorScheme(): ViewerColorScheme {
  return window.matchMedia(darkModeQuery).matches ? "dark" : "light";
}

export function useViewerPreferences() {
  const [preferences, setPreferences] = useState(browserPreferences);
  const systemColorScheme = useSyncExternalStore(
    subscribeToSystemTheme,
    readSystemColorScheme,
  );
  const colorScheme =
    preferences.theme === "system" ? systemColorScheme : preferences.theme;
  useLayoutEffect(() => {
    document.documentElement.setAttribute("data-theme", colorScheme);
  }, [colorScheme]);
  function updatePreferences(next: ViewerPreferences): void {
    setPreferences(next);
    const storage = browserStorageIfAvailable("localStorage");
    if (storage !== null) writeViewerPreferencesIfAvailable(storage, next);
  }
  return { preferences, updatePreferences, colorScheme };
}
