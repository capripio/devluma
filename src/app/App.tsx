import { useState, type ReactNode } from "react";
import { createBrowserRouter, RouterProvider } from "react-router";
import { SetupGate } from "../features/setup/SetupGate";
import { OperationsProvider } from "./operations";
import { routes } from "./routes";
import { StartupGate } from "./startup";

/** App-wide providers, shared with tests (which use a memory router instead). */
export function AppProviders({
  children,
  navigate,
}: {
  children: ReactNode;
  /** Opens a page from outside the router (first-run setup). */
  navigate: (path: string) => void;
}) {
  return (
    <StartupGate>
      <OperationsProvider>
        <SetupGate navigate={navigate}>{children}</SetupGate>
      </OperationsProvider>
    </StartupGate>
  );
}

export function App() {
  const [router] = useState(() => createBrowserRouter(routes));
  return (
    <AppProviders navigate={(path) => void router.navigate(path)}>
      <RouterProvider router={router} />
    </AppProviders>
  );
}
