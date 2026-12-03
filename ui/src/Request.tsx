// The sign-in-free request form (S4-H1) at /helpdesk/request: anyone asks for help, inside the workspace's public frame,
// and is mailed a link to follow the ticket. The page takes a challenge from Helpdesk's public endpoint, solves it with
// the platform's guard (`/_shell/v1/guard.js`, `ferrumGuard.solve`) and only then sends; the honeypot `website` is a field
// no person sees. The server answers alike whether it took the request or kept it as spam.

import { useQuery } from "@tanstack/react-query";
import { type FormEvent, useState } from "react";
import { api, ApiError, bootstrap, type PublicBrand, t as tr, isolate } from "@ferrum/client";
import { Button, Field, FormSkeleton, PublicFrame, StatePanel } from "@ferrum/kit";

/** What the page is given: the challenge and the brand it is drawn in. */
export interface Challenge {
  token: string;
  bits: number;
  brand: { name: string; logo: string | null; accent: string | null } | null;
}

export interface RequestFields {
  name: string;
  email: string;
  subject: string;
  message: string;
  website: string;
}

/** Helpdesk's public endpoints of this workspace. */
export const requestBase = () => `/api/site/${encodeURIComponent(bootstrap()?.workspace.slug ?? "")}/helpdesk`;

/** The platform's proof of work, loaded once. */
let guardScript: Promise<void> | null = null;
function loadGuard(): Promise<void> {
  const g = window as { ferrumGuard?: unknown };
  if (g.ferrumGuard) return Promise.resolve();
  guardScript ??= new Promise<void>((resolve, reject) => {
    const el = document.createElement("script");
    el.src = "/_shell/v1/guard.js";
    el.onload = () => resolve();
    el.onerror = () => reject(new Error("the check that keeps robots out did not load"));
    document.head.appendChild(el);
  });
  return guardScript;
}

async function solveInPage(token: string, bits: number): Promise<string> {
  await loadGuard();
  return (window as unknown as { ferrumGuard: { solve: (t: string, b: number) => Promise<string> } }).ferrumGuard.solve(token, bits);
}

/** Sends a request: the challenge solved first, then the post with its nonce. */
export async function sendRequest(
  fields: RequestFields,
  challenge: Challenge,
  brand: string | null,
  deps: { solve: (token: string, bits: number) => Promise<string>; post: (body: Record<string, unknown>) => Promise<unknown> } = {
    solve: solveInPage,
    post: (body) => api.post(`${requestBase()}/requests`, body),
  },
): Promise<void> {
  const nonce = await deps.solve(challenge.token, challenge.bits);
  await deps.post({ ...fields, token: challenge.token, nonce, brand });
}

/** What a refusal means for the page. */
export type Refused = { kind: "fields"; fields: Record<string, string> } | { kind: "stale" } | { kind: "busy" } | { kind: "unavailable" };

export function refusal(e: unknown): Refused {
  if (e instanceof ApiError) {
    if (e.fields.length > 0) return { kind: "fields", fields: Object.fromEntries(e.fields.map((f) => [f.field, f.message])) };
    if (e.code === "conflict" || e.code === "invalid") return { kind: "stale" };
    if (e.code === "too_many_requests" || e.status === 429) return { kind: "busy" };
  }
  return { kind: "unavailable" };
}

type Stage = { kind: "form" } | { kind: "sending" } | { kind: "done"; email: string } | { kind: "refused"; why: Refused };

/** The form and its states, once the challenge is in. */
export function RequestForm({ challenge, brand, initial = { kind: "form" } }: { challenge: Challenge; brand: string | null; initial?: Stage }) {
  const [fields, setFields] = useState<RequestFields>({ name: "", email: "", subject: "", message: "", website: "" });
  const [stage, setStage] = useState<Stage>(initial);
  const set = (k: keyof RequestFields) => (e: { target: { value: string } }) => setFields((f) => ({ ...f, [k]: e.target.value }));
  const errors = stage.kind === "refused" && stage.why.kind === "fields" ? stage.why.fields : {};

  async function submit(e: FormEvent) {
    e.preventDefault();
    setStage({ kind: "sending" });
    try {
      await sendRequest(fields, challenge, brand);
      setStage({ kind: "done", email: fields.email.trim() });
    } catch (err) {
      setStage({ kind: "refused", why: refusal(err) });
    }
  }

  if (stage.kind === "done") {
    return <StatePanel kind="empty" title={tr("Thank you. We have sent a link to {email} to follow your request.", { email: isolate(stage.email) })} />;
  }
  if (stage.kind === "refused" && stage.why.kind === "stale") {
    return (
      <StatePanel
        kind="failed"
        title={tr("This page is out of date. Reload it and send again.")}
        action={<Button onClick={() => window.location.reload()}>{tr("Reload")}</Button>}
      />
    );
  }
  if (stage.kind === "refused" && stage.why.kind === "busy") {
    return <StatePanel kind="failed" title={tr("Too many requests from here. Try again in an hour.")} />;
  }
  if (stage.kind === "refused" && stage.why.kind === "unavailable") {
    return <StatePanel kind="failed" title={tr("Your request cannot be taken right now. Try again later.")} />;
  }
  return (
    <form className="stack hd-request" onSubmit={submit} noValidate>
      <h1 className="page-title">{tr("Ask for help")}</h1>
      <Field label={tr("Name")} htmlFor="hd-request-name" error={errors.name}>
        <input id="hd-request-name" className="input" required maxLength={120} autoComplete="name" value={fields.name} onChange={set("name")} />
      </Field>
      <Field label={tr("Email")} htmlFor="hd-request-email" error={errors.email}>
        <input id="hd-request-email" className="input" type="email" required maxLength={320} autoComplete="email" value={fields.email} onChange={set("email")} />
      </Field>
      <Field label={tr("Subject")} htmlFor="hd-request-subject" error={errors.subject}>
        <input id="hd-request-subject" className="input" required maxLength={200} value={fields.subject} onChange={set("subject")} />
      </Field>
      <Field label={tr("Message")} htmlFor="hd-request-message" error={errors.message}>
        <textarea id="hd-request-message" className="input" required rows={7} maxLength={10000} value={fields.message} onChange={set("message")} />
      </Field>
      {/* No person sees or fills this. */}
      <input
        name="website"
        aria-hidden="true"
        tabIndex={-1}
        autoComplete="off"
        value={fields.website}
        onChange={set("website")}
        style={{ position: "absolute", left: "-10000px", width: 1, height: 1, overflow: "hidden" }}
      />
      <div className="row">
        <Button type="submit" variant="primary" loading={stage.kind === "sending"}>
          {tr("Send")}
        </Button>
      </div>
    </form>
  );
}

/** The page: a challenge for it (its brand with it), then the form in the public frame. */
export function RequestPage() {
  const brand = new URLSearchParams(globalThis.location?.search ?? "").get("brand");
  const q = useQuery({
    queryKey: ["helpdesk-request", brand],
    queryFn: ({ signal }) => api.get<Challenge>(`${requestBase()}/request`, brand ? { brand } : {}, signal),
    staleTime: Infinity,
    retry: false,
  });
  const shown = q.data?.brand;
  const frameBrand: PublicBrand | null | undefined = shown
    ? { id: "", name: shown.name, css: "", logo: shown.logo, logo_dark: null, favicon: null, footer_text: "", links: [] }
    : undefined;
  return (
    <PublicFrame brand={frameBrand}>
      <div className="hd-request-page" style={shown?.accent ? ({ "--primary": shown.accent } as React.CSSProperties) : undefined}>
        {q.isPending ? (
          <FormSkeleton />
        ) : q.isError ? (
          <StatePanel kind="failed" title={tr("Your request cannot be taken right now. Try again later.")} onRetry={() => q.refetch()} />
        ) : (
          <RequestForm challenge={q.data} brand={brand} />
        )}
      </div>
    </PublicFrame>
  );
}
