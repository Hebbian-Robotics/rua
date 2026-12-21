// @vitest-environment jsdom

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, test } from "vitest";
import { CameraInviteSetup } from "../src/features/cameras/camera-invite-setup.js";

test("camera invites reserve the sim_ prefix only at the start of a name", () => {
  const container = document.createElement("div");
  container.innerHTML = renderToStaticMarkup(
    createElement(
      QueryClientProvider,
      { client: new QueryClient() },
      createElement(CameraInviteSetup),
    ),
  );
  const input = container.querySelector("input");
  if (!input) throw new Error("Missing camera name field");
  input.value = "sim_overhead";
  expect(input.checkValidity()).toBe(false);
  for (const name of ["overhead", "wrist_1", "sim", "left_sim_camera"]) {
    input.value = name;
    expect(input.checkValidity()).toBe(true);
  }
});
