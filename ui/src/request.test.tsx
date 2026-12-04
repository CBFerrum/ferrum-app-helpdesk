// The request form anyone opens without signing in: its fields, the hidden field a person never fills, and the address check.

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { renderToStaticMarkup } from "react-dom/server";
import { MemoryRouter, Route, Routes } from "react-router";
import { describe, expect, it } from "vitest";
import { emailProblem, RequestPage } from "./Request";

describe("the request form", () => {
  const html = renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>
      <MemoryRouter initialEntries={["/request/acme"]}>
        <Routes>
          <Route path="/request/:tenant" element={<RequestPage />} />
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>,
  );

  it("asks for a name, an address, a subject and what happened", () => {
    for (const label of ["Your name", "Your email", "Subject", "What happened?", "Send"]) expect(html).toContain(label);
  });

  it("carries a field hidden from people and from screen readers, for scripts to fill", () => {
    expect(html).toMatch(/aria-hidden="true"[^>]*>\s*<label[^>]*>Leave this empty/);
  });

  it("says what is wrong with an address before anything is sent", () => {
    expect(emailProblem("ada")).toContain("email address");
    expect(emailProblem("ada@cust")).not.toBeNull();
    expect(emailProblem(" ada@cust.test ")).toBeNull();
  });
});
