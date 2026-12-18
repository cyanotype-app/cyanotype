import { useRef, useState, type ReactNode } from "react";
import type { FacesHealth } from "../../api";
import {
  ENV_MBF,
  ENV_R50,
  LICENCE_URL,
  RESTART,
  advice,
  downloadProblem,
  memoryLimitLine,
  mismatch,
  recognizerLine,
  scanLine,
  settingValue,
  smallScanLine,
  weightsLine,
} from "../../facesAdminText";
import { Card, Mono, Notice } from "../../settings/kit";
import { Button } from "../../ui/Button";

/** A block of lines to paste into the env file, with a copy button; when the browser will not copy, the text is selected for Ctrl+C. */
function CopyBlock({ id, label, text }: { id: string; label: string; text: string }) {
  const pre = useRef<HTMLPreElement>(null);
  const [state, setState] = useState<"idle" | "copied" | "manual">("idle");
  function select() {
    const el = pre.current;
    const sel = window.getSelection();
    if (!el || !sel) return;
    const range = document.createRange();
    range.selectNodeContents(el);
    sel.removeAllRanges();
    sel.addRange(range);
  }
  async function copy() {
    try {
      await navigator.clipboard.writeText(text);
      setState("copied");
    } catch {
      select();
      setState("manual");
    }
  }
  return (
    <div className="flex flex-col gap-2">
      <p id={id} className="font-medium">
        {label}
      </p>
      <pre
        ref={pre}
        tabIndex={0}
        aria-labelledby={id}
        className="whitespace-pre-wrap break-all rounded-xl bg-surface p-3 font-mono text-[0.8125rem] leading-relaxed"
      >
        {text}
      </pre>
      <div className="flex flex-wrap items-center gap-3">
        <Button size="sm" onClick={() => void copy()}>
          {state === "copied" ? "Copied" : "Copy lines"}
        </Button>
        <span role="status" className="text-[0.8125rem] text-muted empty:hidden">
          {state === "manual" ? "Could not copy automatically: the lines are selected, press Ctrl+C (or Cmd+C)." : ""}
        </span>
      </div>
    </div>
  );
}

function Recommendation() {
  return (
    <section aria-labelledby="faces-better-title" className="flex flex-col gap-3 rounded-xl border border-line p-3 min-[560px]:p-4">
      <h3 id="faces-better-title" className="font-semibold">
        A more accurate face model is available
      </h3>
      <p>
        ArcFace ResNet-50 makes fewer wrong “Is this X?” suggestions and matches more faces to the right person automatically. On our public test set and on one real library it was
        clearly the most accurate; ArcFace MobileFaceNet sits in between, and is lighter and faster than the current model. The numbers are in{" "}
        <Mono>docs/faces.md</Mono>.
      </p>
      <Notice tone="warn">
        <strong>Licence.</strong> These models come from InsightFace and may be used for <strong>non-commercial research only</strong>. Cyanotype does not ship them: your worker downloads the
        one you choose. Read the{" "}
        <a className="underline underline-offset-2" href={LICENCE_URL} target="_blank" rel="noreferrer">
          InsightFace licence
        </a>{" "}
        before you decide.
      </Notice>
      <CopyBlock id="faces-env-r50" label="Most accurate: ResNet-50 (needs about 200 MB more memory)" text={ENV_R50} />
      <CopyBlock id="faces-env-mbf" label="Lighter: MobileFaceNet (no memory change)" text={ENV_MBF} />
      <p className="text-muted">
        Put the lines in <Mono>.env.prod</Mono>, then recreate the services that read them: <Mono>{RESTART}</Mono>. After the restart the worker downloads the model the first time it needs it,
        then scans the whole library again in the background. Names, answers and corrections are kept, and suggestions fill in as the scan goes. To go back, remove the lines and recreate
        the services.
      </p>
    </section>
  );
}

function Dl({ rows }: { rows: [string, ReactNode][] }) {
  return (
    <dl className="grid grid-cols-1 gap-x-4 gap-y-2 min-[560px]:grid-cols-[max-content_1fr]">
      {rows.map(([k, v]) => (
        <div key={k} className="contents">
          <dt className="text-xs text-muted min-[560px]:pt-0.5">{k}</dt>
          <dd className="min-w-0 break-words">{v}</dd>
        </div>
      ))}
    </dl>
  );
}

/** Admin > Health > Face recognition: what is configured and how it is going (read only: the settings live in the env file), and a suggested change. */
export function FacesCard({ faces: f }: { faces: FacesHealth }) {
  const problem = downloadProblem(f);
  const clash = mismatch(f);
  const a = advice(f);
  const limit = memoryLimitLine(f.worker?.memory_limit_bytes);
  return (
    <Card id="faces-title" title="Face recognition">
      {!f.enabled && (
        <Notice>
          Face recognition is <strong>off</strong>. It is switched on with <Mono>FACES_ENABLED=1</Mono> in <Mono>.env.prod</Mono>; read the privacy notes in <Mono>docs/faces.md</Mono> first.
        </Notice>
      )}
      <Dl
        rows={[
          ["Recognizer", <><strong className="font-medium">{f.recognizer.label}</strong> <span className="text-muted">({f.recognizer.licence})</span></>],
          ["Model", <><Mono>{f.recognizer.model}</Mono> <span className="text-muted">· {recognizerLine(f.recognizer)}</span></>],
          ...(f.enabled ? ([["Weights", weightsLine(f)]] as [string, ReactNode][]) : []),
          ...(f.enabled && f.progress
            ? ([
                [
                  "Scan",
                  <div className="flex flex-col gap-1.5">
                    <span>{scanLine(f.progress)}</span>
                    <progress className="block h-2 w-full max-w-sm appearance-none overflow-hidden rounded-full bg-surface [&::-moz-progress-bar]:bg-accent [&::-webkit-progress-bar]:bg-surface [&::-webkit-progress-value]:bg-accent" max={100} value={f.progress.percent} aria-label="Photos scanned by this model" />
                  </div>,
                ],
              ] as [string, ReactNode][])
            : []),
          ...(f.enabled && f.small_progress
            ? ([
                [
                  "Small faces",
                  <div className="flex flex-col gap-1.5">
                    <span>{smallScanLine(f.small_progress)}</span>
                    <progress className="block h-2 w-full max-w-sm appearance-none overflow-hidden rounded-full bg-surface [&::-moz-progress-bar]:bg-accent [&::-webkit-progress-bar]:bg-surface [&::-webkit-progress-value]:bg-accent" max={Math.max(f.small_progress.total, 1)} value={f.small_progress.scanned} aria-label="Photos searched for small faces" />
                  </div>,
                ],
              ] as [string, ReactNode][])
            : []),
          ...(limit ? ([["Worker", limit]] as [string, ReactNode][]) : []),
        ]}
      />
      {problem && (
        <Notice tone="warn" role="alert">
          {problem}
        </Notice>
      )}
      {clash && (
        <Notice tone="warn" role="alert">
          {clash}
        </Notice>
      )}
      <details>
        <summary className="cursor-pointer text-muted">Settings in effect</summary>
        <div className="mt-2">
          <Dl rows={f.settings.map((s): [string, ReactNode] => [s.name, <Mono key={s.name}>{settingValue(s.value)}</Mono>])} />
          <p className="mt-2 text-[0.8125rem] text-muted">Read only. They are set in <Mono>.env.prod</Mono>; the worker&apos;s come from what it reports.</p>
        </div>
      </details>
      {a === "recommend" && <Recommendation />}
      {a === "note" && (
        <p className="text-muted">
          ArcFace ResNet-50 is more accurate and needs about 200 MB more memory: set <Mono>FACES_RECOGNIZER=arcface-r50</Mono> and <Mono>WORKER_MEM_LIMIT=1536m</Mono> (<Mono>docs/faces.md</Mono>).
        </p>
      )}
    </Card>
  );
}
