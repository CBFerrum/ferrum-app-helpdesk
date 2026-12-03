// The sign-in-free request form (S4-H1): the challenge is solved before anything is posted, and a spent or foreign
// challenge offers a reload rather than a dead end.

import { renderToStaticMarkup } from "react-dom/server";
import { ApiError } from "@ferrum/client";
import { describe, expect, it } from "vitest";
import { type Challenge, refusal, RequestForm, sendRequest } from "./Request";

const challenge: Challenge = { token: "g1.1.1700000000.0011223344556677.tag", bits: 8, brand: null };
const fields = { name: "Ada", email: "ada@shop.test", subject: "Order", message: "Where is it?", website: "" };

describe("Request", () => {
  it("the request page solves the challenge before it posts", async () => {
    const order: string[] = [];
    let sent: Record<string, unknown> | null = null;
    await sendRequest(fields, challenge, "Acme", {
      solve: async (token, bits) => {
        order.push(`solve ${token} ${bits}`);
        return "4242";
      },
      post: async (body) => {
        order.push("post");
        sent = body;
      },
    });
    expect(order).toEqual([`solve ${challenge.token} 8`, "post"]);
    expect(sent).toMatchObject({ ...fields, token: challenge.token, nonce: "4242", brand: "Acme" });
  });

  it("a spent challenge offers a reload", () => {
    expect(refusal(new ApiError(409, "conflict", "this page was already sent"))).toEqual({ kind: "stale" });
    expect(refusal(new ApiError(400, "invalid", "reload it"))).toEqual({ kind: "stale" });
    expect(refusal(new ApiError(429, "too_many_requests", "too many"))).toEqual({ kind: "busy" });
    const html = renderToStaticMarkup(<RequestForm challenge={challenge} brand={null} initial={{ kind: "refused", why: { kind: "stale" } }} />);
    expect(html).toContain("This page is out of date. Reload it and send again.");
    expect(html).toContain("Reload");
  });
});
