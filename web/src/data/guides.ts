// Guide data for /guides and /guides/:slug — one source of truth for the
// index (list + one-line swap) and the detail pages (intro + steps). Content
// is grounded in README's "Connecting clients" table and each tool's official
// config format (opencode.json verified against the installed CLI).
//
// `line` is the compact one-line swap the index previews, on the placeholder
// host gw.local; `base` is the concrete base URL the steps themselves use.

import type { DetailStep } from "@/components/detail-page";

export type GuideCategory = "Terminal" | "IDE" | "Desktop" | "Automation";
export type GuideProtocol = "OpenAI" | "Anthropic";

export interface Guide {
  slug: string;
  title: string;
  description: string;
  category: GuideCategory;
  minutes: number;
  protocol: GuideProtocol;
  line: string;
  base: string;
  logo: string;
  intro: string;
  steps: DetailStep[];
}

/** Placeholder host used across the public site for "your gateway". */
export const GW = "https://gw.local/v1";

export const GUIDE_CATEGORIES: GuideCategory[] = ["Terminal", "IDE", "Desktop", "Automation"];

export const CATEGORY_LABEL: Record<GuideCategory, string> = {
  Terminal: "CLI agents",
  IDE: "Editors",
  Desktop: "Chat apps",
  Automation: "Frameworks",
};

export const ORIGINAL_URL: Record<GuideProtocol, string> = {
  OpenAI: "https://api.openai.com/v1",
  Anthropic: "https://api.anthropic.com",
};

/** The concrete HTTP endpoint a guide's dialect lands on. */
export function guideEndpoint(g: Pick<Guide, "protocol" | "base">): string {
  return g.protocol === "Anthropic" ? `${g.base}/v1/messages` : `${g.base}/chat/completions`;
}

/** A copy-paste probe for the guide's endpoint — the fastest way to prove
 *  the swap worked before finishing the tool's own setup. */
export function guideCurl(g: Pick<Guide, "protocol" | "base">): string {
  if (g.protocol === "Anthropic") {
    return [
      `curl ${g.base}/v1/messages \\`,
      '  -H "x-api-key: sk-wiwi-…" \\',
      '  -H "anthropic-version: 2023-06-01" \\',
      '  -H "content-type: application/json" \\',
      `  -d '{"model":"claude-sonnet-4","max_tokens":16,"messages":[{"role":"user","content":"ping"}]}'`,
    ].join("\n");
  }
  return [
    `curl ${g.base}/chat/completions \\`,
    '  -H "authorization: Bearer sk-wiwi-…" \\',
    '  -H "content-type: application/json" \\',
    `  -d '{"model":"gpt-4o","max_tokens":16,"messages":[{"role":"user","content":"ping"}]}'`,
  ].join("\n");
}

/** The response envelope the probe above returns, per dialect. */
export function guideProbeShape(protocol: GuideProtocol): string {
  return protocol === "Anthropic"
    ? '{\n  "type": "message",\n  "role": "assistant",\n  "content": [{ "type": "text", "text": "…" }],\n  "usage": { "input_tokens": 9, "output_tokens": 1 }\n}'
    : '{\n  "object": "chat.completion",\n  "choices": [{ "message": { "role": "assistant", "content": "…" } }],\n  "usage": { "prompt_tokens": 9, "completion_tokens": 1, "total_tokens": 10 }\n}';
}

export const GUIDES: Guide[] = [
  {
    slug: "claude-code",
    title: "Claude Code",
    description: "Connect Claude Code to the gateway for AI-powered terminal assistance and coding with any model.",
    category: "Terminal",
    minutes: 3,
    protocol: "Anthropic",
    line: "ANTHROPIC_BASE_URL=https://gw.local",
    base: "http://localhost:4000",
    logo: "/logos/latest/claude-code.svg",
    intro:
      "Point Claude Code's Anthropic transport at the gateway. Claude Code speaks the Anthropic Messages dialect, so every model behind wiwi — GPT, Gemini, DeepSeek — works without Claude Code knowing.",
    steps: [
      {
        title: "Mint a virtual key",
        body: "Virtual keys (sk-wiwi-…) are the only credential clients ever see. Create one in the admin UI or via the keys API.",
      },
      {
        title: "Point Claude Code at the gateway",
        body: "Claude Code reads its endpoint from environment variables — no config file needed.",
        code: {
          code: ["export ANTHROPIC_BASE_URL=http://localhost:4000", "export ANTHROPIC_AUTH_TOKEN=sk-wiwi-…"].join("\n"),
          label: "env",
        },
      },
      {
        title: "Run it",
        body: "Start Claude Code as usual. Any model name your wiwi config exposes is selectable.",
        code: { code: "claude", label: "terminal" },
      },
    ],
  },
  {
    slug: "codex-cli",
    title: "Codex CLI",
    description: "Use the gateway with OpenAI's Codex CLI for AI-powered terminal coding.",
    category: "Terminal",
    minutes: 3,
    protocol: "OpenAI",
    line: 'base_url = "' + GW + '"',
    base: "http://localhost:4000/v1",
    logo: "/logos/latest/codex-cli.svg",
    intro:
      "Codex CLI speaks the OpenAI Responses dialect natively — one of wiwi's three inbound surfaces. Point it at the gateway and every outbound provider becomes available to Codex.",
    steps: [
      {
        title: "Point Codex at the gateway",
        body: "Codex reads its endpoint from the environment.",
        code: { code: "export OPENAI_BASE_URL=http://localhost:4000/v1", label: "env" },
      },
      {
        title: "Authenticate",
        body: "Log in with a virtual key as the API key (or set OPENAI_API_KEY).",
        code: { code: "export OPENAI_API_KEY=sk-wiwi-…", label: "env" },
      },
      {
        title: "Run it",
        body: "Pick any model exposed by your wiwi config — the Responses dialect is translated to whatever the backing provider speaks.",
        code: { code: "codex --model gpt-4o", label: "terminal" },
      },
    ],
  },
  {
    slug: "opencode",
    title: "OpenCode",
    description: "Use the gateway with OpenCode CLI for AI-powered development workflows.",
    category: "Terminal",
    minutes: 3,
    protocol: "OpenAI",
    line: '"baseURL": "' + GW + '"',
    base: "http://localhost:4000/v1",
    logo: "/logos/latest/opencode.svg",
    intro:
      "OpenCode's provider system is config-file driven: declare a custom provider pointing at the gateway's OpenAI-compatible endpoint and its models become available in the TUI and `opencode run`.",
    steps: [
      {
        title: "Mint a virtual key",
        body: "Create a virtual key (sk-wiwi-…) in the admin UI — OpenCode never needs a real provider key.",
      },
      {
        title: "Declare the provider",
        body: "Add a provider block to opencode.json (project root) or ~/.config/opencode/opencode.json. The npm field selects OpenCode's OpenAI-compatible SDK adapter.",
        code: {
          code: [
            "{",
            '  "$schema": "https://opencode.ai/config.json",',
            '  "provider": {',
            '    "wiwi": {',
            '      "npm": "@ai-sdk/openai-compatible",',
            '      "name": "wiwi",',
            '      "options": {',
            '        "baseURL": "http://localhost:4000/v1",',
            '        "apiKey": "sk-wiwi-…"',
            "      },",
            '      "models": {',
            '        "gpt-4o": { "name": "gpt-4o" },',
            '        "claude-sonnet-4": { "name": "claude-sonnet-4" }',
            "      }",
            "    }",
            "  }",
            "}",
          ].join("\n"),
          label: "opencode.json",
        },
      },
      {
        title: "Run it",
        body: "Start the TUI and pick a wiwi model, or run one-shot with the provider/model slug.",
        code: {
          code: ["opencode                       # TUI — select a wiwi model", 'opencode run -m wiwi/gpt-4o "hi"'].join("\n"),
          label: "terminal",
        },
      },
      {
        title: "Why it works",
        body: "wiwi speaks the OpenAI Chat Completions dialect on /v1, so OpenCode's openai-compatible adapter handles the transport while wiwi translates to whichever provider backs the model.",
      },
    ],
  },
  {
    slug: "gemini-cli",
    title: "Gemini CLI",
    description: "Run Google's open-source terminal agent through the gateway's OpenAI-compatible endpoint.",
    category: "Terminal",
    minutes: 3,
    protocol: "OpenAI",
    line: "OPENAI_BASE_URL=" + GW,
    base: "http://localhost:4000/v1",
    logo: "/logos/latest/gemini-cli.svg",
    intro:
      "Run Google's open-source Gemini CLI through the gateway. The CLI talks to the Gemini API, so point it at a wiwi deployment that exposes your Gemini-family models through an OpenAI-compatible route, or use a fork such as one with OpenAI provider support.",
    steps: [
      {
        title: "Mint a virtual key",
        body: "Create a virtual key (sk-wiwi-…) in the admin UI. Each tool gets its own key, budget and logs.",
      },
      {
        title: "Point the CLI at the gateway",
        body: "Set the base URL and key in your shell.",
        code: {
          code: ["export OPENAI_BASE_URL=http://localhost:4000/v1", "export OPENAI_API_KEY=sk-wiwi-…"].join("\n"),
          label: "env",
        },
      },
      {
        title: "Run it",
        body: "Start the CLI and pick a model your wiwi config exposes.",
        code: { code: "gemini", label: "terminal" },
      },
    ],
  },
  {
    slug: "aider",
    title: "Aider",
    description: "Pair-program in your terminal with any model behind the gateway.",
    category: "Terminal",
    minutes: 2,
    protocol: "OpenAI",
    line: "--openai-api-base " + GW,
    base: "http://localhost:4000/v1",
    logo: "/logos/latest/aider.svg",
    intro:
      "Aider supports any OpenAI-compatible endpoint. Prefix the model with openai/ so Aider uses the generic OpenAI client against wiwi.",
    steps: [
      {
        title: "Mint a virtual key",
        body: "Create a virtual key (sk-wiwi-…) in the admin UI. Each tool gets its own key, budget and logs.",
      },
      {
        title: "Point Aider at the gateway",
        body: "Aider reads the base URL and key from the environment.",
        code: {
          code: ["export OPENAI_API_BASE=http://localhost:4000/v1", "export OPENAI_API_KEY=sk-wiwi-…"].join("\n"),
          label: "env",
        },
      },
      {
        title: "Run it",
        body: "Use the openai/ prefix with any model name from your wiwi config.",
        code: { code: "aider --model openai/gpt-4o", label: "terminal" },
      },
    ],
  },
  {
    slug: "cursor",
    title: "Cursor",
    description: "Use the gateway with Cursor in plan and agent mode. Tab autocomplete and inline edit stay on Cursor's backend.",
    category: "IDE",
    minutes: 4,
    protocol: "OpenAI",
    line: "Override OpenAI Base URL → " + GW,
    base: "http://localhost:4000/v1",
    logo: "/logos/latest/cursor.svg",
    intro:
      "Use the gateway as a custom OpenAI-compatible endpoint in Cursor. Agent and chat modes route through wiwi; Cursor's tab autocomplete keeps using Cursor's own backend.",
    steps: [
      {
        title: "Open model settings",
        body: "Cursor Settings → Models → OpenAI API Key. Enable the override so Cursor sends requests to your endpoint instead of its own.",
      },
      {
        title: "Point Cursor at the gateway",
        body: "Set the base URL to your wiwi deployment's /v1 path and paste a virtual key as the API key.",
        code: {
          code: ["Base URL:  http://localhost:4000/v1", "API Key:   sk-wiwi-…"].join("\n"),
          label: "cursor settings",
        },
      },
      {
        title: "Add models",
        body: "Add the model names exactly as they appear in your wiwi model list. Requests arrive on /v1/chat/completions and are translated by the hub.",
      },
    ],
  },
  {
    slug: "cline",
    title: "Cline",
    description: "Integrate the gateway with Cline for AI-powered coding assistance directly in VS Code.",
    category: "IDE",
    minutes: 3,
    protocol: "OpenAI",
    line: '"openAiBaseUrl": "' + GW + '"',
    base: "http://localhost:4000/v1",
    logo: "/logos/latest/cline.svg",
    intro:
      "Configure Cline with an OpenAI-compatible provider pointing at the gateway for AI-powered coding assistance directly in VS Code.",
    steps: [
      {
        title: "Open Cline settings",
        body: "In VS Code, open the Cline extension settings and pick API Provider → OpenAI Compatible.",
      },
      {
        title: "Enter the gateway endpoint",
        body: "Set the base URL and paste a virtual key. Cline sends standard Chat Completions requests.",
        code: {
          code: [
            "Base URL:  http://localhost:4000/v1",
            "API Key:   sk-wiwi-…",
            "Model ID:  gpt-4o   # any model in your wiwi model list",
          ].join("\n"),
          label: "cline settings",
        },
      },
      {
        title: "Verify",
        body: "Send a test prompt. The request shows up in wiwi's request logs (Console → Request logs) with model, tokens, and cost.",
      },
    ],
  },
  {
    slug: "continue",
    title: "Continue",
    description: "Use the gateway with Continue's open-source assistant for VS Code, JetBrains and the CLI.",
    category: "IDE",
    minutes: 3,
    protocol: "OpenAI",
    line: "apiBase: " + GW,
    base: "http://localhost:4000/v1",
    logo: "/logos/latest/continue.png",
    intro:
      "Use the gateway with Continue's open-source AI code assistant CLI. Continue supports OpenAI-compatible providers via its config file.",
    steps: [
      {
        title: "Add a provider block",
        body: "In Continue's config, define a provider with the gateway's base URL and a virtual key.",
        code: {
          code: [
            "name: wiwi",
            "version: 1",
            "models:",
            "  - name: gpt-4o",
            "    provider: openai",
            "    model: gpt-4o",
            "    apiBase: http://localhost:4000/v1",
            "    apiKey: sk-wiwi-…",
          ].join("\n"),
          label: "config.yaml",
        },
      },
      {
        title: "Run it",
        body: "Continue sends Chat Completions to the gateway; wiwi routes to whichever provider backs the model.",
      },
    ],
  },
  {
    slug: "roo-code",
    title: "Roo Code",
    description: "Route every Roo Code mode in VS Code through the gateway.",
    category: "IDE",
    minutes: 3,
    protocol: "OpenAI",
    line: "Base URL → " + GW,
    base: "http://localhost:4000/v1",
    logo: "/logos/latest/roo-code.svg",
    intro: "Roo Code ships an OpenAI Compatible provider. Every mode (Code, Architect, Ask, Debug) then routes through wiwi.",
    steps: [
      {
        title: "Mint a virtual key",
        body: "Create a virtual key (sk-wiwi-…) in the admin UI. Each tool gets its own key, budget and logs.",
      },
      {
        title: "Add the provider",
        body: "Roo Code settings → API Provider → OpenAI Compatible.",
        code: {
          code: ["Base URL:  http://localhost:4000/v1", "API Key:   sk-wiwi-…", "Model:     gpt-4o"].join("\n"),
          label: "roo code settings",
        },
      },
      {
        title: "Use it",
        body: "Pick any model wiwi exposes. Requests appear in the gateway's request logs with usage and cost.",
      },
    ],
  },
  {
    slug: "kilo-code",
    title: "Kilo Code",
    description: "Use the gateway as Kilo Code's OpenAI-compatible provider.",
    category: "IDE",
    minutes: 3,
    protocol: "OpenAI",
    line: "Base URL → " + GW,
    base: "http://localhost:4000/v1",
    logo: "/logos/latest/kilo-code.svg",
    intro: "Kilo Code is an open-source VS Code agent with an OpenAI Compatible provider option.",
    steps: [
      {
        title: "Mint a virtual key",
        body: "Create a virtual key (sk-wiwi-…) in the admin UI. Each tool gets its own key, budget and logs.",
      },
      {
        title: "Add the provider",
        body: "Kilo Code settings → API Provider → OpenAI Compatible.",
        code: {
          code: ["Base URL:  http://localhost:4000/v1", "API Key:   sk-wiwi-…", "Model:     gpt-4o"].join("\n"),
          label: "kilo code settings",
        },
      },
      {
        title: "Use it",
        body: "Switch models freely; wiwi handles routing, failover and budgets.",
      },
    ],
  },
  {
    slug: "zed",
    title: "Zed",
    description: "Register the gateway as an OpenAI-compatible provider for Zed's Agent Panel.",
    category: "IDE",
    minutes: 4,
    protocol: "OpenAI",
    line: '"api_url": "' + GW + '"',
    base: "http://localhost:4000/v1",
    logo: "/logos/latest/zed.svg",
    intro:
      "Register the gateway as an OpenAI-compatible provider in Zed's settings so the Agent Panel and inline assist can use any wiwi model.",
    steps: [
      {
        title: "Mint a virtual key",
        body: "Create a virtual key (sk-wiwi-…) in the admin UI. Each tool gets its own key, budget and logs.",
      },
      {
        title: "Add the provider",
        body: "Add this to ~/.config/zed/settings.json, then paste the virtual key when Zed prompts for the provider's API key.",
        code: {
          code: [
            "{",
            '  "language_models": {',
            '    "openai_compatible": {',
            '      "wiwi": {',
            '        "api_url": "http://localhost:4000/v1",',
            '        "available_models": [',
            '          { "name": "gpt-4o", "max_tokens": 128000 }',
            "        ]",
            "      }",
            "    }",
            "  }",
            "}",
          ].join("\n"),
          label: "settings.json",
        },
      },
      {
        title: "Select the model",
        body: "Open the Agent Panel and choose the wiwi model.",
      },
    ],
  },
  {
    slug: "github-copilot",
    title: "GitHub Copilot",
    description: "Use the gateway as a model provider in GitHub's Copilot desktop app for agent sessions with any model.",
    category: "Desktop",
    minutes: 4,
    protocol: "OpenAI",
    line: "Provider endpoint → " + GW,
    base: "http://localhost:4000/v1",
    logo: "/logos/latest/github-copilot.svg",
    intro:
      "Use the gateway as a model provider in GitHub's Copilot desktop app for agent sessions with any model. The app's provider list accepts custom OpenAI-compatible endpoints (BYOK).",
    steps: [
      {
        title: "Add a custom provider",
        body: "In the Copilot app's model settings, add a provider with an OpenAI-compatible endpoint.",
        code: {
          code: ["Base URL:  http://localhost:4000/v1", "API Key:   sk-wiwi-…"].join("\n"),
          label: "copilot settings",
        },
      },
      {
        title: "Select models",
        body: "Models from your wiwi config appear in the picker. Agent sessions run against wiwi and are logged with full usage and cost.",
      },
    ],
  },
  {
    slug: "open-webui",
    title: "Open WebUI",
    description: "Add the gateway as an OpenAI connection in a self-hosted chat UI.",
    category: "Desktop",
    minutes: 3,
    protocol: "OpenAI",
    line: "OPENAI_API_BASE_URL=" + GW,
    base: "http://localhost:4000/v1",
    logo: "/logos/latest/open-webui.svg",
    intro:
      "Open WebUI connects to any OpenAI API. Add wiwi as a connection and every model in your config appears in the model picker.",
    steps: [
      {
        title: "Mint a virtual key",
        body: "Create a virtual key (sk-wiwi-…) in the admin UI. Each tool gets its own key, budget and logs.",
      },
      {
        title: "Add a connection",
        body: "Admin Panel → Settings → Connections → OpenAI API → add.",
        code: {
          code: ["URL:  http://localhost:4000/v1", "Key:  sk-wiwi-…"].join("\n"),
          label: "open webui",
        },
      },
      {
        title: "Or set it at startup",
        body: "Pass the connection as environment variables when running the container.",
        code: {
          code: [
            "docker run -d -p 3000:8080 \\",
            "  -e OPENAI_API_BASE_URL=http://localhost:4000/v1 \\",
            "  -e OPENAI_API_KEY=sk-wiwi-… \\",
            "  ghcr.io/open-webui/open-webui:main",
          ].join("\n"),
          label: "terminal",
        },
      },
    ],
  },
  {
    slug: "librechat",
    title: "LibreChat",
    description: "Define the gateway as a custom endpoint in librechat.yaml.",
    category: "Desktop",
    minutes: 4,
    protocol: "OpenAI",
    line: 'baseURL: "' + GW + '"',
    base: "http://localhost:4000/v1",
    logo: "/logos/latest/librechat.svg",
    intro:
      "Define wiwi as a custom endpoint in librechat.yaml. LibreChat lists the gateway's models automatically when fetch is enabled.",
    steps: [
      {
        title: "Mint a virtual key",
        body: "Create a virtual key (sk-wiwi-…) in the admin UI. Each tool gets its own key, budget and logs.",
      },
      {
        title: "Add a custom endpoint",
        body: "In librechat.yaml:",
        code: {
          code: [
            "endpoints:",
            "  custom:",
            '    - name: "wiwi"',
            '      apiKey: "${WIWI_API_KEY}"',
            '      baseURL: "http://localhost:4000/v1"',
            "      models:",
            '        default: ["gpt-4o"]',
            "        fetch: true",
          ].join("\n"),
          label: "librechat.yaml",
        },
      },
      {
        title: "Set the key",
        body: "Put the virtual key in LibreChat's .env and restart.",
        code: { code: "WIWI_API_KEY=sk-wiwi-…", label: ".env" },
      },
    ],
  },
  {
    slug: "n8n",
    title: "n8n",
    description: "Connect n8n workflow automation to the gateway for AI-powered automation pipelines.",
    category: "Automation",
    minutes: 5,
    protocol: "OpenAI",
    line: "Base URL: " + GW,
    base: "http://localhost:4000/v1",
    logo: "/logos/latest/n8n.svg",
    intro:
      "Connect n8n workflow automation to the gateway for AI-powered automation pipelines. n8n's OpenAI and OpenAI-compatible nodes work unchanged.",
    steps: [
      {
        title: "Add OpenAI credentials",
        body: "In n8n, create OpenAI credentials with your gateway URL and a virtual key.",
        code: {
          code: ["Base URL:  http://localhost:4000/v1", "API Key:   sk-wiwi-…"].join("\n"),
          label: "n8n credentials",
        },
      },
      {
        title: "Use the OpenAI node",
        body: "Standard Chat Model / completion nodes send /v1/chat/completions. Set the model field to any model your wiwi config exposes.",
      },
      {
        title: "Observe",
        body: "Each workflow execution appears in wiwi's logs with per-step token usage and cost — useful for budgeting automation workloads.",
      },
    ],
  },
  {
    slug: "langchain",
    title: "LangChain",
    description: "Point ChatOpenAI at the gateway with a one-line base_url change.",
    category: "Automation",
    minutes: 2,
    protocol: "OpenAI",
    line: 'ChatOpenAI(base_url="' + GW + '")',
    base: "http://localhost:4000/v1",
    logo: "/logos/latest/langchain.svg",
    intro:
      "LangChain's OpenAI and Anthropic chat models accept a base URL, so pointing them at wiwi is a one-line change.",
    steps: [
      {
        title: "Mint a virtual key",
        body: "Create a virtual key (sk-wiwi-…) in the admin UI. Each tool gets its own key, budget and logs.",
      },
      {
        title: "Python",
        body: "Use ChatOpenAI with the gateway's base URL.",
        code: {
          code: [
            "from langchain_openai import ChatOpenAI",
            "",
            "llm = ChatOpenAI(",
            '    model="gpt-4o",',
            '    base_url="http://localhost:4000/v1",',
            '    api_key="sk-wiwi-…",',
            ")",
            'print(llm.invoke("Hello").content)',
          ].join("\n"),
          label: "python",
        },
      },
      {
        title: "Any model",
        body: "Change model= to any name your wiwi config exposes — Claude, Gemini, DeepSeek — with no other code changes.",
      },
    ],
  },
  {
    slug: "vercel-ai-sdk",
    title: "Vercel AI SDK",
    description: "Create an OpenAI-compatible provider for generateText and streamText.",
    category: "Automation",
    minutes: 3,
    protocol: "OpenAI",
    line: 'createOpenAICompatible({ baseURL: "' + GW + '" })',
    base: "http://localhost:4000/v1",
    logo: "/logos/latest/vercel-ai-sdk.svg",
    intro:
      "Create an OpenAI-compatible provider pointed at wiwi and use it with generateText, streamText and tool calling.",
    steps: [
      {
        title: "Mint a virtual key",
        body: "Create a virtual key (sk-wiwi-…) in the admin UI. Each tool gets its own key, budget and logs.",
      },
      {
        title: "Install",
        body: "Add the AI SDK and the OpenAI-compatible provider.",
        code: { code: "npm install ai @ai-sdk/openai-compatible", label: "terminal" },
      },
      {
        title: "Create the provider",
        body: "Use it anywhere the SDK accepts a model.",
        code: {
          code: [
            'import { createOpenAICompatible } from "@ai-sdk/openai-compatible";',
            'import { generateText } from "ai";',
            "",
            "const wiwi = createOpenAICompatible({",
            '  name: "wiwi",',
            '  baseURL: "http://localhost:4000/v1",',
            "  apiKey: process.env.WIWI_API_KEY,",
            "});",
            "",
            "const { text } = await generateText({",
            '  model: wiwi("gpt-4o"),',
            '  prompt: "Hello",',
            "});",
          ].join("\n"),
          label: "ts",
        },
      },
    ],
  },
];
