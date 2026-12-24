/** Display name for a profile the user has not named themselves. */
export function suggestedProfileName(providerLabel: string, model: string): string {
  const provider = providerLabel.trim();
  const modelName = model.trim();
  if (!provider && !modelName) return "默认配置";
  if (!provider) return modelName;
  if (!modelName) return provider;
  return `${provider} · ${modelName}`;
}

/**
 * True when `name` is still an automatic label for this endpoint.
 * Saved names use the provider id (`minimax · MiniMax-M3.1-Flash`); the
 * settings form also shows the preset label (`MiniMax`). Both count.
 */
export function profileNameFollowsEndpoint(
  name: string,
  providerId: string,
  providerLabel: string,
  model: string,
): boolean {
  const trimmed = name.trim();
  if (!trimmed || trimmed === "默认配置") return true;
  const id = providerId.trim();
  const label = providerLabel.trim();
  const modelName = model.trim();
  const automatic = new Set<string>();
  if (id) automatic.add(id);
  if (label) automatic.add(label);
  if (modelName) automatic.add(modelName);
  for (const provider of [id, label]) {
    if (!provider) continue;
    automatic.add(suggestedProfileName(provider, modelName));
  }
  return automatic.has(trimmed);
}

/** Keep a hand-typed name. Rewrite a name that still tracks the old endpoint. */
export function renamedProfileName(input: {
  name: string;
  providerId: string;
  providerLabel: string;
  model: string;
  nextProviderLabel: string;
  nextModel: string;
}): string {
  if (
    !profileNameFollowsEndpoint(
      input.name,
      input.providerId,
      input.providerLabel,
      input.model,
    )
  ) {
    return input.name;
  }
  return suggestedProfileName(input.nextProviderLabel, input.nextModel);
}

export type ProfileRow = {
  id: string;
  name: string;
  provider: string;
  baseUrl: string;
  model: string;
};

/** The open profile shows the form, not the last saved snapshot. */
export function visibleProfiles(
  saved: ProfileRow[] | undefined,
  live: ProfileRow,
): ProfileRow[] {
  if (!saved?.length) {
    return [
      {
        ...live,
        id: live.id || "default",
        name: live.name || "默认配置",
      },
    ];
  }
  return saved.map((item) =>
    item.id === live.id
      ? {
          ...item,
          name: live.name,
          provider: live.provider,
          baseUrl: live.baseUrl,
          model: live.model,
        }
      : item,
  );
}

/** A stored name already includes the model. Do not append it again. */
export function profileOptionLabel(item: {
  name?: string;
  provider?: string;
  model?: string;
}): string {
  const name = item.name?.trim() ?? "";
  if (name) return name;
  return suggestedProfileName(item.provider ?? "", item.model ?? "");
}
