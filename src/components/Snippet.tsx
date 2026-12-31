import { CopyButton } from "./CopyButton";

/** Text to copy into a terminal or a settings file. */
export function Snippet({ title, text }: { title: string; text: string }) {
  return (
    <div className="flex flex-col gap-1">
      <h3 className="font-medium">{title}</h3>
      <div className="flex items-start justify-between gap-2 rounded-md bg-surface-sunken p-3">
        <pre className="overflow-x-auto font-mono text-xs">{text}</pre>
        <CopyButton value={text} label={title} />
      </div>
    </div>
  );
}
