import { StrictMode } from "react";
import { createRoot } from "react-dom/client";

import App from "@/App";
import {
  applyThemeToDocument,
  getInitialTheme,
  ThemeProvider,
} from "@/lib/theme/theme-provider";
import "@/index.css";

applyThemeToDocument(getInitialTheme());

const rootElement = document.getElementById("root");
if (!rootElement) {
  throw new Error("Root element #root was not found.");
}

createRoot(rootElement).render(
  <StrictMode>
    <ThemeProvider>
      <App />
    </ThemeProvider>
  </StrictMode>,
);
