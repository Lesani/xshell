import React from "react";
import ReactDOM from "react-dom/client";
import App from "./App";
import "./App.css";
import { installPageZoomGuard } from "./tabs/pageZoom";

// The page never zooms; only a Tab's font size does (#139).
installPageZoomGuard(window);

ReactDOM.createRoot(document.getElementById("root") as HTMLElement).render(
  <React.StrictMode>
    <App />
  </React.StrictMode>,
);
