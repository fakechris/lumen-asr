import assert from "node:assert/strict";
import test from "node:test";

import {
  profileNameFollowsEndpoint,
  profileOptionLabel,
  renamedProfileName,
  suggestedProfileName,
  visibleProfiles,
} from "../src/profileLabel.ts";

test("suggested name matches the saved id form and the preset label form", () => {
  assert.equal(suggestedProfileName("", ""), "默认配置");
  assert.equal(suggestedProfileName("minimax", ""), "minimax");
  assert.equal(suggestedProfileName("", "MiniMax-M3.1-Flash"), "MiniMax-M3.1-Flash");
  assert.equal(
    suggestedProfileName("minimax", "MiniMax-M3.1-Flash"),
    "minimax · MiniMax-M3.1-Flash",
  );
  assert.equal(
    suggestedProfileName("DeepSeek", "deepseek-chat"),
    "DeepSeek · deepseek-chat",
  );
});

test("an automatic MiniMax name follows a provider change to DeepSeek", () => {
  const next = renamedProfileName({
    name: "minimax · MiniMax-M3.1-Flash",
    providerId: "minimax",
    providerLabel: "MiniMax",
    model: "MiniMax-M3.1-Flash",
    nextProviderLabel: "DeepSeek",
    nextModel: "deepseek-chat",
  });
  assert.equal(next, "DeepSeek · deepseek-chat");
  assert.equal(
    profileNameFollowsEndpoint(
      "MiniMax · MiniMax-M3.1-Flash",
      "minimax",
      "MiniMax",
      "MiniMax-M3.1-Flash",
    ),
    true,
  );
  assert.equal(
    profileNameFollowsEndpoint("minimax", "minimax", "MiniMax", "MiniMax-M3.1-Flash"),
    true,
  );
  assert.equal(
    profileNameFollowsEndpoint(
      "MiniMax-M3.1-Flash",
      "minimax",
      "MiniMax",
      "MiniMax-M3.1-Flash",
    ),
    true,
  );
  assert.equal(profileNameFollowsEndpoint("", "minimax", "MiniMax", "MiniMax-M3"), true);
  assert.equal(
    profileNameFollowsEndpoint("默认配置", "minimax", "MiniMax", "MiniMax-M3"),
    true,
  );
});

test("a hand-typed profile name stays when the provider changes", () => {
  assert.equal(
    renamedProfileName({
      name: "我的翻译",
      providerId: "minimax",
      providerLabel: "MiniMax",
      model: "MiniMax-M3.1-Flash",
      nextProviderLabel: "DeepSeek",
      nextModel: "deepseek-chat",
    }),
    "我的翻译",
  );
});

test("the open config option uses the live name once", () => {
  const rows = visibleProfiles(
    [
      {
        id: "default",
        name: "minimax · MiniMax-M3.1-Flash",
        provider: "minimax",
        baseUrl: "https://api.minimaxi.com/v1",
        model: "MiniMax-M3.1-Flash",
      },
      {
        id: "other",
        name: "本地",
        provider: "ollama",
        baseUrl: "http://127.0.0.1:11434/v1",
        model: "qwen3.5:9b",
      },
    ],
    {
      id: "default",
      name: "DeepSeek · deepseek-chat",
      provider: "deepseek",
      baseUrl: "https://api.deepseek.com/v1",
      model: "deepseek-chat",
    },
  );
  assert.equal(profileOptionLabel(rows[0]), "DeepSeek · deepseek-chat");
  assert.equal(profileOptionLabel(rows[1]), "本地");
  assert.equal(
    profileOptionLabel({
      name: "",
      provider: "deepseek",
      model: "deepseek-chat",
    }),
    "deepseek · deepseek-chat",
  );
});
