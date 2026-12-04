// The request form anyone may use without signing in (S4-H1): /helpdesk/request/{workspace}, with no bar and no person, in the
// workspace's brand. A page that asks for help from strangers asks the platform for a challenge (a small proof of work solved
// while the person types), sends it back with a hidden field no person fills, and says only that the request was received:
// what happens next arrives by email, at the address given.

import { type FormEvent, useEffect, useRef, useState } from "react";
import { useParams } from "react-router";
import { api, errorMessage, shell, t } from "@ferrum/client";
import { Alert, Button, Field, Spinner, StatePanel, PublicFrame } from "@ferrum/kit";

/** The solver the platform serves to public pages (`ferrumGuard.solve(token, bits) -> nonce`). */
interface Guard {
  solve(token: string, bits: number): Promise<string>;
}
interface Challenge {
  token: string;
  bits: number;
}

const SOLVER = "/_shell/v1/guard.js";

/** Loads the solver once; a page that cannot load it cannot ask. */
function solver(): Promise<Guard> {
  const have = (globalThis as { ferrumGuard?: Guard }).ferrumGuard;
  if (have) return Promise.resolve(have);
  return new Promise((resolve, reject) => {
    const script = document.createElement("script");
    script.src = SOLVER;
    script.onload = () => {
      const g = (globalThis as { ferrumGuard?: Guard }).ferrumGuard;
      if (g) resolve(g);
      else reject(new Error("no solver"));
    };
    script.onerror = () => reject(new Error("no solver"));
    document.head.appendChild(script);
  });
}

/** What is wrong with the address typed, before anything is sent; the server checks again. */
export function emailProblem(v: string): string | null {
  const a = v.trim();
  return /^[^\s@]+@[^\s@.]+(\.[^\s@.]+)+$/.test(a) && a.length <= 254 ? null : t("Enter an email address we can answer.");
}

export function RequestPage() {
  useEffect(() => shell().ready(), []);
  const { tenant = "" } = useParams();
  const base = `/api/site/${encodeURIComponent(tenant)}/helpdesk`;
  const [name, setName] = useState("");
  const [email, setEmail] = useState("");
  const [subject, setSubject] = useState("");
  const [message, setMessage] = useState("");
  const [website, setWebsite] = useState("");
  const [busy, setBusy] = useState(false);
  const [done, setDone] = useState(false);
  const [refusal, setRefusal] = useState<string | null>(null);
  // The challenge is asked for as the page opens and solved while the person types.
  const solved = useRef<Promise<{ token: string; nonce: string }> | null>(null);
  const ask = () => {
    solved.current = Promise.all([api.get<Challenge>(`${base}/request/challenge`), solver()]).then(async ([c, g]) => ({ token: c.token, nonce: await g.solve(c.token, c.bits) }));
    solved.current.catch(() => undefined);
  };
  useEffect(ask, []); // eslint-disable-line react-hooks/exhaustive-deps
  const problem = email.trim() ? emailProblem(email) : null;
  const send = async (e: FormEvent) => {
    e.preventDefault();
    if (busy || emailProblem(email)) return;
    setBusy(true);
    setRefusal(null);
    try {
      const guard = await (solved.current ?? Promise.reject(new Error("no challenge")));
      await api.post(`${base}/requests`, { name: name.trim(), email: email.trim(), subject: subject.trim(), message: message.trim(), guard: { ...guard, website } });
      setDone(true);
    } catch (err) {
      // A spent or stale challenge is asked for again: the next press works.
      setRefusal(errorMessage(err));
      ask();
    } finally {
      setBusy(false);
    }
  };
  return (
    <PublicFrame>
      <main className="hd-request stack">
        <h1 className="page-title">{t("Ask for help")}</h1>
        {done ? (
          <StatePanel kind="empty" title={t("We have your request")}>
            {t("We wrote to the address you gave, with a link to follow it. Our answer will come there.")}
          </StatePanel>
        ) : (
          <form className="stack" onSubmit={(e) => void send(e)} noValidate>
            {refusal && <Alert tone="error">{refusal}</Alert>}
            <Field label={t("Your name")} htmlFor="hd-name">
              <input id="hd-name" className="input" required maxLength={140} autoComplete="name" value={name} onChange={(e) => setName(e.target.value)} />
            </Field>
            <Field label={t("Your email")} htmlFor="hd-email" error={problem ?? undefined}>
              <input id="hd-email" className="input" type="email" required maxLength={254} autoComplete="email" value={email} onChange={(e) => setEmail(e.target.value)} />
            </Field>
            <Field label={t("Subject")} htmlFor="hd-subject">
              <input id="hd-subject" className="input" required maxLength={300} value={subject} onChange={(e) => setSubject(e.target.value)} />
            </Field>
            <Field label={t("What happened?")} htmlFor="hd-message">
              <textarea id="hd-message" className="input" required rows={7} maxLength={20000} value={message} onChange={(e) => setMessage(e.target.value)} />
            </Field>
            {/* The honeypot: a person never sees it, a script that fills every field does. */}
            <div aria-hidden="true" style={{ position: "absolute", left: "-10000px" }}>
              <label htmlFor="hd-website">{t("Leave this empty")}</label>
              <input id="hd-website" tabIndex={-1} autoComplete="off" value={website} onChange={(e) => setWebsite(e.target.value)} />
            </div>
            <div className="row">
              <Button type="submit" variant="primary" loading={busy} disabled={!name.trim() || !email.trim() || !subject.trim() || !message.trim() || !!emailProblem(email)}>
                {t("Send")}
              </Button>
              {!solved.current && <Spinner label={t("Getting ready")} />}
            </div>
          </form>
        )}
      </main>
    </PublicFrame>
  );
}
