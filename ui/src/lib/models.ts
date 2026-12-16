// Model catalogues for the hosted CLI runners. These are passed verbatim to
// `claude --model` / `codex -m`, so values must be ids the CLIs accept.
// Last refreshed 2026-12 from Anthropic's model status page and the models
// `codex debug models` marks as listed.

export interface KnownModel {
  value: string;
  label: string;
}

export const CLAUDE_MODELS: KnownModel[] = [
  { value: "claude-fable-5-2", label: "Claude Fable 5.2" },
  { value: "claude-opus-5-5", label: "Claude Opus 5.5" },
  { value: "claude-sonnet-5-5", label: "Claude Sonnet 5.5" },
  { value: "claude-haiku-5-5", label: "Claude Haiku 5.5" },
  { value: "claude-fable-5-1", label: "Claude Fable 5.1" },
  { value: "claude-fable-5", label: "Claude Fable 5" },
  { value: "claude-opus-5", label: "Claude Opus 5" },
  { value: "claude-opus-4-8", label: "Claude Opus 4.8" },
  { value: "claude-opus-4-7", label: "Claude Opus 4.7" },
  { value: "claude-opus-4-6", label: "Claude Opus 4.6" },
  { value: "claude-sonnet-5", label: "Claude Sonnet 5" },
  { value: "claude-sonnet-4-6", label: "Claude Sonnet 4.6" },
  { value: "claude-haiku-4-5", label: "Claude Haiku 4.5" },
];

export const CODEX_MODELS: KnownModel[] = [
  { value: "gpt-6.3-astra", label: "GPT-6.3 Astra" },
  { value: "gpt-6.2-astra", label: "GPT-6.2 Astra" },
  { value: "gpt-6.2-sol", label: "GPT-6.2 Sol" },
  { value: "gpt-6.1-terra", label: "GPT-6.1 Terra" },
  { value: "gpt-6.1-sol", label: "GPT-6.1 Sol" },
  { value: "gpt-6-astra", label: "GPT-6 Astra" },
  { value: "gpt-6-sol", label: "GPT-6 Sol" },
  { value: "gpt-6-luna", label: "GPT-6 Luna" },
  { value: "gpt-5.6-luna", label: "GPT-5.6 Luna" },
];

/** The catalogue for a runner kind, or null when models are free-form. */
export function knownModelsFor(kind: string): KnownModel[] | null {
  switch (kind) {
    case "claude_code":
      return CLAUDE_MODELS;
    case "codex":
      return CODEX_MODELS;
    default:
      return null;
  }
}

/** Friendly label for a model id, falling back to the raw id. */
export function modelLabel(kind: string, model: string): string {
  const match = knownModelsFor(kind)?.find((m) => m.value === model);
  return match ? match.label : model;
}
