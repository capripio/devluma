import { useEffect, useRef } from "react";
import { useOnOperationsSettled } from "../../app/operations";
import { events, ipc } from "../../lib/ipc";
import { useAsync } from "../../lib/useAsync";

/** `services::health`, checked again whenever a service changes or an operation ends. */
export function useHealth() {
  const health = useAsync(ipc.getHealth);
  const refresh = useRef(health.refresh);
  useEffect(() => {
    refresh.current = health.refresh;
  });
  useEffect(() => {
    let unlisten: (() => void) | undefined;
    let disposed = false;
    events
      .onServiceState(() => refresh.current())
      .then((fn) => (disposed ? fn() : (unlisten = fn)))
      .catch(() => {});
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);
  useOnOperationsSettled(() => true, health.refresh);
  return health.status === "success" ? health.data : null;
}
