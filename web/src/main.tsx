import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { RouterProvider } from "@tanstack/react-router";
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { retryRead } from "./api/queries";
import { TooltipProvider } from "./components/ui/tooltip";
import "./design-system.css";
import { PreferencesProvider } from "./preferences";
import { router } from "./router";
import { applyStoredTheme } from "./theme";

const queryClient = new QueryClient({
  defaultOptions: { queries: { retry: retryRead, staleTime: 5_000 } },
});

// Before the first render, so the stored preference never flashes.
applyStoredTheme();
createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <QueryClientProvider client={queryClient}>
      <PreferencesProvider>
        <TooltipProvider delayDuration={300}>
          <RouterProvider router={router} />
        </TooltipProvider>
      </PreferencesProvider>
    </QueryClientProvider>
  </StrictMode>,
);
