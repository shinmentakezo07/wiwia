// Landing — public marketing front door for the gateway: hero with trust
// badges, feature grid, hub-and-spoke graph, tabbed code examples, pricing
// strip, FAQ accordion, enterprise CTA, and final CTA. All in wiwi's dark
// design system.

import { useEffect, useRef, useState, type CSSProperties } from "react";
import { Link } from "react-router-dom";
import {
  ArrowRight,
  BookOpen,
  Check,
  ChevronDown,
  Copy,
  KeyRound,
  GitBranch,
  HeartPulse,
  Layers,
  Minus,
  Server,
  Terminal,
  Timer,
} from "lucide-react";
import { Card } from "@/components/ui";
import { GraphSection, OpenAIIcon, AnthropicIcon, GeminiIcon, OpenRouterIcon, MoonshotIcon } from "@/components/AnimatedBeam";
import { EnterpriseShowcase } from "@/components/landing/EnterpriseShowcase";
import { QuickstartBand } from "@/components/landing/QuickstartBand";
import { HERO_BEAMS_FULL, HeroBeamBackdrop } from "@/components/HeroBeamBackdrop";
import { HeroConsole } from "@/components/landing/HeroConsole";

const MONO = "ui-monospace, SFMono-Regular, Menlo, monospace";

// Sets data-in="true" once the element scrolls into view (one-shot).
function InView({ className, children }: { className?: string; children: React.ReactNode }) {
  const ref = useRef<HTMLDivElement>(null);
  const [inView, setInView] = useState(false);
  useEffect(() => {
    const el = ref.current;
    if (!el) return;
    if (typeof IntersectionObserver === "undefined") { setInView(true); return; }
    const io = new IntersectionObserver(([e]) => {
      if (e?.isIntersecting) { setInView(true); io.disconnect(); }
    }, { threshold: 0.35 });
    io.observe(el);
    return () => io.disconnect();
  }, []);
  return <div ref={ref} className={className} data-in={inView ? "true" : "false"}>{children}</div>;
}

// ── data ───────────────────────────────────────────────────────────────────

const STATS = [
  { value: "3", label: "Inbound dialects" },
  { value: "13", label: "Provider types" },
  { value: "MIT", label: "Licence" },
  { value: "1", label: "Process" },
];

// ── Platform capabilities ──────────────────────────────────────────────────

const features: { icon: React.ReactNode; title: string; description: string; slug: string }[] = [
  {
    icon: (
      <svg className="h-8 w-8" fill="none" xmlns="http://www.w3.org/2000/svg" viewBox="0 0 148 139">
        <path d="M0 37C0 16.5655 16.5655 0 37 0h73.217c20.434 0 37 16.5655 37 37v65c0 20.435-16.566 37-37 37H37c-20.4345 0-37-16.565-37-37V37Z" fill="#626264" />
        <path d="M69.5 73.266h8.9015c-.913 6.1626.4793 18.1453 13.3522 16.7758v18.1452c.1141 1.484 1.3695 4.656 5.4778 5.478h22.5965c1.711-.685 5.204-2.739 5.477-5.478V87.3029c-.228-2.1683-1.643-6.5049-5.477-6.5049H91.7537c-1.4836-.2282-3.766-2.3965-3.766-6.5049v-9.5862c0-4.1084 2.2824-6.2767 3.766-6.5049h28.0743c3.834 0 5.249-4.3367 5.477-6.505V30.8128c-.273-2.7389-3.766-4.7931-5.477-5.4778H97.2315c-4.1083.8216-5.3637 3.9942-5.4778 5.4778v18.1453C78.8808 47.5887 77.4885 59.5714 78.4015 65.734H69.5c.913-6.1626-.4793-18.1453-13.3522-16.7759V30.8128c-.1141-1.4836-1.3695-4.6562-5.4778-5.4778H28.0739c-1.7118.6847-5.2039 2.7389-5.4778 5.4778V51.697c.2282 2.1683 1.6433 6.505 5.4778 6.505h28.0739c1.4836.2282 3.766 2.3965 3.766 6.5049v9.5862c0 4.1084-2.2824 6.2767-3.766 6.5049H28.0739c-3.8345 0-5.2496 4.3366-5.4778 6.5049v20.8841c.2739 2.739 3.766 4.793 5.4778 5.478H50.67c4.1083-.822 5.3637-3.994 5.4778-5.478V90.0418C69.0207 91.4113 70.413 79.4286 69.5 73.266Z" fill="#D0D0C6" />
        <path d="M32.1823 36.5517c0-1.6568 1.3431-3 3-3h8.3793c1.6568 0 3 1.3432 3 3v8.3793c0 1.6569-1.3432 3-3 3h-8.3793c-1.6569 0-3-1.3431-3-3v-8.3793ZM32.1823 93.3842c0-1.6568 1.3431-3 3-3h8.3793c1.6568 0 3 1.3432 3 3v8.3798c0 1.656-1.3432 3-3 3h-8.3793c-1.6569 0-3-1.344-3-3v-8.3798ZM101.34 36.5517c0-1.6568 1.343-3 3-3h8.379c1.657 0 3 1.3432 3 3v8.3793c0 1.6569-1.343 3-3 3h-8.379c-1.657 0-3-1.3431-3-3v-8.3793ZM101.34 93.3842c0-1.6568 1.343-3 3-3h8.379c1.657 0 3 1.3432 3 3v8.3798c0 1.656-1.343 3-3 3h-8.379c-1.657 0-3-1.344-3-3v-8.3798Z" fill="#4D4D4B" />
      </svg>
    ),
    title: "Unified API Interface",
    description: "Keep your existing OpenAI SDK code—just change the base URL and you're live.",
    slug: "unified-api-interface",
  },
  {
    icon: (
      <svg className="h-8 w-8" fill="none" xmlns="http://www.w3.org/2000/svg" viewBox="0 0 161 162">
        <path d="M23.0177 83.7271c1.2867.7188 2.4615.7548 3.7173.1867 2.8495-1.2891 3.7334-4.781 4.0121-7.8961 1.8361-20.5263 15.1133-28.817 21.9943-30.4143v4.0142c0 1.0129.1453 2.0784.823 2.8313 1.9947 2.2161 4.935.2011 6.3149-1.2938l9.9138-9.5172c2.5987-2.4255 2.0358-5.1903.8612-6.7116-.4863-.6297-1.1446-1.1063-1.7072-1.6689l-9.0678-9.0678c-2.6759-2.6759-4.901-1.6366-6.2104-.172-.7243.8102-.9275 1.9274-.9275 3.0141v5.4855c-24.4947 7.6902-31.8565 30.4463-32.8183 44.1047-.1946 2.7635.6759 5.7542 3.0946 7.1052Z" fill="#48474F" />
        <circle cx="107.069" cy="31.7241" r="31.7241" fill="#E9A92E" />
        <circle cx="131.259" cy="125.707" r="29.7414" fill="#CC595E" />
        <circle cx="34.8966" cy="125.31" r="34.8966" fill="#5891D1" />
        <path d="M137.617 94.0779c7.388-3.5978 3.803-18.7268.621-27.183-.393-1.046-1.058-1.9757-1.945-2.6551-2.966-2.2705-5.081-2.8945-7.216-1.9595-2.68 1.1738-2.826 4.7445-1.856 7.5047 2.248 6.3907 2.652 12.7538 2.52 15.5761-.719 8.8109 5.766 9.6595 7.876 8.7168ZM97.1552 140.379c4.7588-1.586 5.9478 3.834 5.9478 6.742s-1.189 8.327-5.9478 6.741v5.552c-1.3219 1.454-4.6793 3.727-7.5345 1.189l-13.7363-11.975c-.9143-.797-.9143-2.218 0-3.015l13.7363-11.975c2.8552-2.538 6.2126-.264 7.5345 1.19v5.551Z" fill="#48474F" />
      </svg>
    ),
    title: "Multi-provider Support",
    description: "Reach twelve provider types through one integration — no vendor lock-in, switch models instantly.",
    slug: "multi-provider-support",
  },
  {
    icon: (
      <svg className="h-8 w-8" fill="none" xmlns="http://www.w3.org/2000/svg" viewBox="0 0 161 161">
        <circle cx="80.5" cy="80.5" r="61.457" fill="#C9C4BE" />
        <path d="M79.3967 16.4772c9.7693-.0828 19.4297 2.1253 28.2543 6.459 8.824 4.3337 16.583 10.6798 22.691 18.5606 6.108 7.8807 10.407 17.0911 12.574 26.9375 1.548 7.0349 1.979 14.2639 1.293 21.4059-.453 4.7166-5.128 7.5983-9.736 6.4926-4.511-1.0825-7.243-5.5932-6.986-10.225.053-.9481.08-1.9033.08-2.865 0-27.1944-21.33-49.2402-47.641-49.2402-26.3109.0001-47.6397 22.0459-47.6397 49.2402 0 1.2363.0443 2.4618.1311 3.6751.331 4.6252-2.3245 9.1778-6.8146 10.3361-4.5924 1.1846-9.3198-1.6229-9.8475-6.3362-.7977-7.1257-.4816-14.3569.9539-21.4132 2.0102-9.8817 6.1631-19.1633 12.1455-27.1465 5.9825-7.9833 13.6392-14.4605 22.3935-18.9434 8.7544-4.4828 18.379-6.8546 28.1485-6.9375Z" fill="url(#feat-gauge)" />
        <path d="M80.5 0C124.959 0 161 36.0411 161 80.5c0 44.459-36.041 80.5-80.5 80.5C36.0411 161 0 124.959 0 80.5 0 36.0411 36.0411 0 80.5 0Zm0 19.043c-33.9418 0-61.457 27.5152-61.457 61.457 0 33.942 27.5153 61.457 61.457 61.457 33.942 0 61.457-27.515 61.457-61.457 0-33.9417-27.515-61.457-61.457-61.457Z" fill="#626264" />
        <circle cx="80.5001" cy="80.5" r="9.08871" fill="#000" />
        <path d="M78.7973 81.3148c-2.1067-2.6761-1.46-6.5836 1.3966-8.4383l31.5091-20.4577c1.114-.7236 2.597-.4783 3.419.5658.828 1.0527.709 2.5654-.274 3.4756l-27.5671 25.522c-2.4805 2.2965-6.3926 1.9888-8.4836-.6674Z" fill="#000" />
        <defs>
          <linearGradient id="feat-gauge" x1="23.0599" y1="63.7339" x2="137.463" y2="63.7339" gradientUnits="userSpaceOnUse">
            <stop stopColor="#E25137" /><stop offset=".134763" stopColor="#E96131" /><stop offset=".293302" stopColor="#E29231" /><stop offset=".441502" stopColor="#E2A635" /><stop offset=".569022" stopColor="#D0AC3E" /><stop offset=".699989" stopColor="#8CBF3F" /><stop offset=".834403" stopColor="#2E9E4E" /><stop offset="1" stopColor="#178977" />
          </linearGradient>
        </defs>
      </svg>
    ),
    title: "Performance Monitoring",
    description: "Compare latency, cost, and quality across models to pick the best fit for each use case.",
    slug: "performance-monitoring",
  },
  {
    icon: (
      <svg className="h-8 w-8" fill="none" xmlns="http://www.w3.org/2000/svg" viewBox="0 0 129 152">
        <path d="M118.381 21.1753 70.5943 1.62615c-4.9904-2.013897-7.8284-2.317207-13.0328 0L9.77459 21.1753l-.0891.0474C5.82278 23.2738 0 26.3657 0 42.1726v36.2022c0 20.6417 18.8226 60.8432 60.4576 72.3802 1.4143.392 2.9281.392 4.3427.001 41.7327-11.535 63.3557-51.7388 63.3557-72.3812V42.1726c0-15.8069-5.823-18.8988-9.686-20.9499l-.089-.0474Z" fill="#616163" />
        <path d="m66.2822 65.1639 7.0841 7.394 7.0841 7.3939-47.633 45.6372c-5.0184 4.808-13.018 8.254-18.2735 3.706-.5899-.51-1.1093-1.085-1.5611-1.739-3.43011-4.963.1412-11.461 4.4979-15.635l48.8015-46.7571Z" fill="#E6B747" />
        <path d="M52.2287 132.374c-.4652 1.972-1.3275 3.355-2.8848 4.234-4.1117 2.323-9.0459-.669-12.3609-4.032l-6.1944-6.284 25.6352-23.841 5.713 5.796c3.5601 3.611 6.7166 9.897 2.7433 13.048-.3041.241-.6408.449-1.0152.626-3.0352 1.428-6.4373-.596-8.7922-2.985l-5.6571 5.421c2.1087 2.139 3.5026 5.093 2.8131 8.017Z" fill="#E6B747" />
        <ellipse cx="90.8676" cy="57.9235" rx="30.0478" ry="28.9618" fill="#E6B747" />
        <ellipse cx="91.2293" cy="57.5615" rx="10.8607" ry="11.2227" fill="#616163" />
      </svg>
    ),
    title: "Secure Key Management",
    description: "One dashboard for all your provider keys—no more scattered credentials or exposed secrets.",
    slug: "secure-key-management",
  },
  {
    icon: (
      <svg className="h-8 w-8" fill="none" xmlns="http://www.w3.org/2000/svg" viewBox="0 0 144 141">
        <path d="m21.3493 85.4372 49.8235 5.7766 1.0679-.0084 49.7503-5.7682c8.206-.6034 23.894-7.8197 20.998-31.858.603-8.4471-5.141-25.4139-32.944-25.7035C105.459 17.2564 91.5915 0 72.0322 0h-.7239C52.1312 0 37.8816 17.2564 33.2959 27.8757 5.49266 28.1653-.251398 45.1321.351984 53.5792-2.54419 77.6175 13.1434 84.8338 21.3493 85.4372Z" fill="#D4CFCB" />
        <path d="M17.377 78.7269c0-6.0751 4.9248-11 11-11h87.331c6.075 0 11 4.9249 11 11v14.2022c0 6.0751-4.925 10.9999-11 10.9999H28.377c-6.0752 0-11-4.9248-11-10.9999V78.7269ZM17.377 115.653c0-6.075 4.9248-11 11-11h87.331c6.075 0 11 4.925 11 11v14.202c0 6.075-4.925 11-11 11H28.377c-6.0752 0-11-4.925-11-11v-14.202Z" fill="#59595B" />
        <rect x="28.2378" y="79.3116" width="49.959" height="13.0328" rx="6.51639" fill="#2F3032" />
        <rect x="28.2378" y="117.686" width="49.959" height="13.0328" rx="6.51639" fill="#2F3032" />
        <circle cx="107.521" cy="84.7419" r="5.43033" fill="#77B359" />
        <circle cx="106.797" cy="126.012" r="3.98224" fill="#77B359" />
      </svg>
    ),
    title: "Self-hosted",
    description: "One process on your own infrastructure, with SQLite by default and Postgres when you need it.",
    slug: "self-hosted",
  },
  {
    icon: (
      <svg className="h-8 w-8" fill="none" xmlns="http://www.w3.org/2000/svg" viewBox="0 0 144 144">
        <rect x="10" y="20" width="124" height="94" rx="16" fill="#0F172A" />
        <rect x="24" y="34" width="96" height="6" rx="3" fill="#4ADE80" />
        <rect x="24" y="50" width="72" height="6" rx="3" fill="#38BDF8" />
        <rect x="24" y="66" width="54" height="6" rx="3" fill="#A855F7" />
        <circle cx="40" cy="96" r="10" fill="#22C55E" />
        <path d="M40 90c-3.3137 0-6 2.6863-6 6s2.6863 6 6 6 6-2.6863 6-6" stroke="#DCFCE7" strokeWidth="2" strokeLinecap="round" />
      </svg>
    ),
    title: "Cost-aware analytics",
    description: "See requests, tokens, total spend, and average cost per 1K tokens across 7 or 30 days.",
    slug: "cost-aware-analytics",
  },
  {
    icon: (
      <svg className="h-8 w-8" fill="none" xmlns="http://www.w3.org/2000/svg" viewBox="0 0 144 144">
        <rect x="14" y="22" width="116" height="100" rx="12" fill="#020617" />
        <rect x="30" y="40" width="20" height="54" rx="4" fill="#38BDF8" />
        <rect x="62" y="30" width="20" height="64" rx="4" fill="#A855F7" />
        <rect x="94" y="52" width="20" height="42" rx="4" fill="#22C55E" />
        <circle cx="38" cy="106" r="3" fill="#38BDF8" />
        <circle cx="70" cy="106" r="3" fill="#A855F7" />
        <circle cx="102" cy="106" r="3" fill="#22C55E" />
      </svg>
    ),
    title: "Per-model/provider breakdown",
    description: "Break down usage and spend by provider and model so you can quickly spot expensive outliers.",
    slug: "per-model-provider-breakdown",
  },
  {
    icon: (
      <svg className="h-8 w-8" fill="none" xmlns="http://www.w3.org/2000/svg" viewBox="0 0 144 144">
        <rect x="16" y="24" width="112" height="96" rx="12" fill="#020617" />
        <path d="M36 92c8 0 8-16 16-16s8 16 16 16 8-16 16-16 8 16 16 16" stroke="#22C55E" strokeWidth="3" strokeLinecap="round" />
        <circle cx="40" cy="52" r="6" fill="#F97316" />
        <circle cx="72" cy="44" r="6" fill="#F97316" />
        <circle cx="104" cy="60" r="6" fill="#F97316" />
      </svg>
    ),
    title: "Errors & reliability monitoring",
    description: "Monitor error rate, cache hit rate, and reliability trends directly from the dashboard.",
    slug: "errors-reliability-monitoring",
  },
  {
    icon: (
      <svg className="h-8 w-8" fill="none" xmlns="http://www.w3.org/2000/svg" viewBox="0 0 144 144">
        <rect x="14" y="24" width="116" height="96" rx="12" fill="#020617" />
        <rect x="30" y="40" width="84" height="14" rx="4" fill="#0EA5E9" />
        <rect x="30" y="62" width="56" height="10" rx="3" fill="#4ADE80" />
        <rect x="30" y="80" width="72" height="10" rx="3" fill="#A855F7" />
        <circle cx="40" cy="102" r="4" fill="#4ADE80" />
        <circle cx="60" cy="102" r="4" fill="#38BDF8" />
        <circle cx="80" cy="102" r="4" fill="#F97316" />
      </svg>
    ),
    title: "Project-level usage explorer",
    description: "Drill into each project's requests, models, errors, cache, and costs with dedicated charts and tables.",
    slug: "project-level-usage-explorer",
  },
  {
    icon: (
      <svg className="h-8 w-8" fill="none" xmlns="http://www.w3.org/2000/svg" viewBox="0 0 144 144">
        <rect x="24" y="16" width="96" height="112" rx="8" fill="#616163" />
        <rect x="34" y="28" width="76" height="88" rx="4" fill="#D4CFCB" />
        <rect x="44" y="42" width="56" height="6" rx="2" fill="#4ADE80" />
        <rect x="44" y="56" width="40" height="6" rx="2" fill="#38BDF8" />
        <rect x="44" y="70" width="48" height="6" rx="2" fill="#A855F7" />
        <rect x="44" y="84" width="36" height="6" rx="2" fill="#F97316" />
        <rect x="44" y="98" width="52" height="6" rx="2" fill="#22C55E" />
        <circle cx="44" cy="45" r="2" fill="#020617" />
        <circle cx="44" cy="59" r="2" fill="#020617" />
        <circle cx="44" cy="73" r="2" fill="#020617" />
        <circle cx="44" cy="87" r="2" fill="#020617" />
        <circle cx="44" cy="101" r="2" fill="#020617" />
      </svg>
    ),
    title: "Enterprise Audit Logs",
    description: "Track who did what, when, and maintain compliance with comprehensive audit trails.",
    slug: "audit-logs",
  },
  {
    icon: (
      <svg className="h-8 w-8" fill="none" xmlns="http://www.w3.org/2000/svg" viewBox="0 0 144 144">
        <path d="M72 12L24 32v40c0 33.137 21.49 62.627 48 72 26.51-9.373 48-38.863 48-72V32L72 12Z" fill="#616163" />
        <path d="M72 24L36 40v28c0 26.51 17.192 50.102 36 57.6 18.808-7.498 36-31.09 36-57.6V40L72 24Z" fill="#4ADE80" />
        <path d="M64 72l-8-8-6 6 14 14 24-24-6-6-18 18Z" fill="#020617" />
      </svg>
    ),
    title: "Durable stream journals",
    description: "Every encoded SSE frame is journaled, so a reconnecting client can replay a stream even after a restart.",
    slug: "stream-journals",
  },
];

const tier1Features = features.slice(0, 3);
const tier2Features = features.slice(3);

const CODE_EXAMPLES: { label: string; code: string }[] = [
  {
    label: "curl",
    code: `curl -X POST http://localhost:4000/v1/chat/completions \\
  -H "Content-Type: application/json" \\
  -H "Authorization: Bearer $WIWI_VIRTUAL_KEY" \\
  -d '{
  "model": "gpt-4o",
  "messages": [
    {"role": "user", "content": "Hello, how are you?"}
  ]
}'`,
  },
  {
    label: "typescript",
    code: `import OpenAI from "openai";

const client = new OpenAI({
  apiKey: process.env.WIWI_VIRTUAL_KEY,
  baseURL: "http://localhost:4000/v1/"
});

const response = await client.chat.completions.create({
  model: "gpt-4o",
  messages: [
    { role: "user", content: "Hello, how are you?" }
  ]
});

console.log(response.choices[0].message.content);`,
  },
  {
    label: "next.js",
    code: `import { createOpenAI } from "@ai-sdk/openai";
import { generateText } from "ai";

const gateway = createOpenAI({
  baseURL: "http://localhost:4000/v1",
  apiKey: process.env.WIWI_VIRTUAL_KEY,
});

const { text } = await generateText({
  model: gateway("gpt-5"),
  prompt: "Write a vegetarian lasagna recipe for 4 people.",
});`,
  },
  {
    label: "python",
    code: `import openai

client = openai.OpenAI(
    api_key="YOUR_WIWI_VIRTUAL_KEY",
    base_url="http://localhost:4000/v1"
)

response = client.chat.completions.create(
    model="gpt-4o",
    messages=[{"role": "user", "content": "Hello, how are you?"}]
)
print(response.choices[0].message.content)`,
  },
  {
    label: "java",
    code: `import com.theokanning.openai.OpenAiService;
import com.theokanning.openai.completion.chat.*;

import java.util.List;

public class Main {
    public static void main(String[] args) {
        String apiKey = System.getenv("WIWI_VIRTUAL_KEY");
        OpenAiService service = new OpenAiService(apiKey, 60);
        service.setOpenAiApiUrl("http://localhost:4000/v1/");

        ChatMessage message = new ChatMessage("user", "Hello, how are you?");
        ChatCompletionRequest request = ChatCompletionRequest.builder()
            .model("gpt-4o")
            .messages(List.of(message))
            .build();

        ChatCompletionResult result = service.createChatCompletion(request);
        System.out.println(result.getChoices().get(0).getMessage().getContent());
    }
}`,
  },
  {
    label: "rust",
    code: `use openai_api_rs::v1::chat::{ChatCompletionMessage, ChatCompletionRequest};
use openai_api_rs::v1::OpenAI;
use std::env;

#[tokio::main]
async fn main() {
    let api_key = env::var("WIWI_VIRTUAL_KEY").unwrap();
    let openai = OpenAI::new(&api_key).with_base_url("http://localhost:4000/v1");

    let request = ChatCompletionRequest::new(
        "gpt-4o",
        vec![ChatCompletionMessage::user("Hello, how are you?")]
    );

    let response = openai.chat().create(request).await.unwrap();
    println!("{}", response.choices[0].message.content);
}`,
  },
  {
    label: "go",
    code: `package main

import (
    "context"
    "fmt"
    "os"

    openai "github.com/sashabaranov/go-openai"
)

func main() {
    client := openai.NewClientWithConfig(openai.DefaultConfig(
        os.Getenv("WIWI_VIRTUAL_KEY"),
        "http://localhost:4000/v1",
    ))
    resp, err := client.CreateChatCompletion(
        context.Background(),
        openai.ChatCompletionRequest{
            Model: "gpt-4o",
            Messages: []openai.ChatCompletionMessage{
                {Role: openai.ChatMessageRoleUser, Content: "Hello, how are you?"},
            },
        },
    )
    if err != nil { panic(err) }
    fmt.Println(resp.Choices[0].Message.Content)
}`,
  },
  {
    label: "php",
    code: `<?php
require 'vendor/autoload.php';

$client = OpenAI::client('YOUR_WIWI_VIRTUAL_KEY', [
    'base_uri' => 'http://localhost:4000/v1',
]);

$response = $client->chat()->create([
    'model' => 'gpt-4o',
    'messages' => [
        ['role' => 'user', 'content' => 'Hello, how are you?']
    ],
]);

echo $response['choices'][0]['message']['content'];
?>`,
  },
  {
    label: "ruby",
    code: `require "openai"

client = OpenAI::Client.new(
  access_token: ENV["WIWI_VIRTUAL_KEY"],
  uri_base: "http://localhost:4000/v1"
)

response = client.chat(
  parameters: {
    model: "gpt-4o",
    messages: [{ role: "user", content: "Hello, how are you?" }]
  }
)

puts response.dig("choices", 0, "message", "content")`,
  },
];

const PRICING = [
  {
    icon: Server,
    name: "Self-host",
    price: "Free",
    description: "Run the whole gateway on your own infrastructure. MIT-licensed, with SQLite by default and Postgres when you need it.",
    featured: true,
  },
  {
    icon: KeyRound,
    name: "Bring your own keys",
    price: "No fee",
    description: "Route through your own provider accounts and pay providers directly. There is no platform fee and no token markup.",
  },
];

const FAQ = [
  {
    q: "What makes WIWI Gateway different from OpenRouter?",
    a: "You run it. The gateway is MIT-licensed and self-hosted, so keys, logs, and budgets stay on your infrastructure. It also accepts three inbound dialects natively — OpenAI Chat, OpenAI Responses, and Anthropic Messages — so Claude Code and Codex CLI work against any provider.",
  },
  {
    q: "Which providers does it support?",
    a: "Twelve outbound provider types: OpenAI, Anthropic, Gemini, OpenRouter, NVIDIA NIM, GMI Cloud, B.AI, OpenCode, Cline, Hermes, IFM, and any OpenAI-compatible endpoint. Model names come from your own model_list, so the catalog is whatever you configure.",
  },
  {
    q: "What happens when a provider fails?",
    a: "Retryable upstream errors (408, 429, 500, 502, 503, 504, 529) trigger backoff and a retry against another key or deployment. Keys that keep failing cool down, and an optional healer probes them with a one-token request.",
  },
  {
    q: "How much does it cost?",
    a: "Nothing for the software. You pay your providers directly at their rates. There is no platform fee, no credit balance, and no per-seat licence; enterprise support is a separate conversation.",
  },
];

const COMPARISON = [
  { feature: "Self-hosted", wiwi: true, openrouter: false, litellm: true, portkey: true },
  { feature: "Open source", wiwi: true, openrouter: false, litellm: true, portkey: false },
  { feature: "Three inbound dialects", wiwi: true, openrouter: false, litellm: false, portkey: false },
  { feature: "Virtual keys", wiwi: true, openrouter: true, litellm: true, portkey: true },
  { feature: "Key pools + weighted round-robin", wiwi: true, openrouter: true, litellm: true, portkey: true },
  { feature: "Per-key budgets & rate limits", wiwi: true, openrouter: false, litellm: true, portkey: true },
  { feature: "Cost tracking per key/model/provider", wiwi: true, openrouter: true, litellm: true, portkey: true },
  { feature: "Retries & fallbacks", wiwi: true, openrouter: true, litellm: true, portkey: true },
  { feature: "Admin web UI", wiwi: true, openrouter: false, litellm: true, portkey: true },
  { feature: "No token markup", wiwi: true, openrouter: false, litellm: true, portkey: false },
];

// ── small components ───────────────────────────────────────────────────────

function CodeTabs() {
  const [idx, setIdx] = useState(0);
  const [copied, setCopied] = useState(false);
  const tab = CODE_EXAMPLES[idx];
  return (
    <div className="relative">
      <div className="flex items-center gap-1 overflow-x-auto rounded-[10px] border border-[var(--admin-border)] bg-[var(--admin-surface)] p-1">
        {CODE_EXAMPLES.map((t, i) => (
          <button
            key={t.label}
            onClick={() => { setIdx(i); setCopied(false); }}
            className={`shrink-0 whitespace-nowrap rounded-md px-3.5 py-1.5 text-[12px] font-medium transition-colors ${
              i === idx
                ? "bg-blue-500/10 text-blue-300"
                : "text-[var(--admin-text-dim)] hover:bg-white/[0.03] hover:text-[var(--admin-text-muted)]"
            }`}
          >
            {t.label}
          </button>
        ))}
        <button
          onClick={async () => { await navigator.clipboard.writeText(tab.code); setCopied(true); setTimeout(() => setCopied(false), 1500); }}
          className="ml-auto flex shrink-0 items-center gap-1 rounded-md px-2.5 py-1.5 text-[11px] text-[var(--admin-text-dim)] transition-colors hover:text-[var(--admin-text)]"
        >
          {copied ? <Check size={12} /> : <Copy size={12} />}
          {copied ? "Copied" : "Copy"}
        </button>
      </div>
      <div className="mt-2.5 overflow-hidden rounded-[10px] border border-[var(--admin-border)] bg-[var(--admin-surface)]">
        <div className="flex items-center gap-1.5 border-b border-[var(--admin-border)] px-3.5 py-2">
          <span className="h-2.5 w-2.5 rounded-full bg-red-500/60" />
          <span className="h-2.5 w-2.5 rounded-full bg-amber-500/60" />
          <span className="h-2.5 w-2.5 rounded-full bg-green-500/60" />
          <span className="ml-2 admin-label text-[10px]">{tab.label}</span>
        </div>
        <pre className="overflow-x-auto px-3.5 py-3 text-[12px] leading-relaxed" style={{ fontFamily: MONO }}>
          <code className="text-[var(--admin-text-muted)]">{tab.code}</code>
        </pre>
      </div>
    </div>
  );
}

function CheckIcon({ yes, strong = false }: { yes: boolean; strong?: boolean }) {
  return (
    <span className="inline-flex items-center justify-center">
      {yes ? (
        <span
          className={`cmp-tick inline-flex h-6 w-6 items-center justify-center rounded-full ${
            strong ? "bg-blue-500/15 text-blue-300 ring-1 ring-blue-400/30" : "bg-emerald-500/10 text-emerald-400"
          }`}
        >
          <Check size={13} strokeWidth={2.5} aria-hidden />
        </span>
      ) : (
        <Minus size={14} className="text-[var(--admin-text-dim)] opacity-60" aria-hidden />
      )}
      <span className="sr-only">{yes ? "Yes" : "No"}</span>
    </span>
  );
}

// Steps mirror docs/QUICKSTART.md. The third copyable command mints the key;
// the send call itself is named in the step detail so the card stays scannable.
const SETUP_STEPS: { title: string; detail: string; command: string }[] = [
  {
    title: "Configure once",
    detail: "Copy the example config and point it at your provider keys.",
    command: "cp wiwi.yaml.example wiwi.yaml",
  },
  {
    title: "Start the gateway",
    detail: "Binds 0.0.0.0:4000 by default.",
    command: "wiwi --config wiwi.yaml",
  },
  {
    title: "Mint + send",
    detail: "Create a virtual key, then call any dialect at :4000.",
    command: 'curl -X POST localhost:4000/admin/keys/generate -H "Authorization: Bearer $WIWI_MASTER_KEY" -d \'{"name":"my-client"}\'',
  },
];

// ── page ───────────────────────────────────────────────────────────────────

export function LandingPage() {
  return (
    <div className="space-y-16 pb-24">
      {/* ══ hero ══ */}
      <section className="full-bleed relative flex min-h-[calc(100vh-64px)] items-center justify-center overflow-hidden bg-[var(--admin-bg)] px-6 sm:px-12">
        {/* Animated beam backdrop — the sole ambient effect on pure black */}
        <div className="hero-orb-1 pointer-events-none absolute left-[8%] top-[6%] h-[380px] w-[380px] rounded-full bg-brand-500/20 blur-[110px]" aria-hidden />
        <div className="hero-orb-2 pointer-events-none absolute right-[6%] top-[18%] h-[340px] w-[340px] rounded-full bg-cyan-500/15 blur-[110px]" aria-hidden />
        <div className="hero-orb-3 pointer-events-none absolute bottom-[4%] left-[38%] h-[300px] w-[300px] rounded-full bg-fuchsia-500/10 blur-[110px]" aria-hidden />
        <div className="hero-grid pointer-events-none absolute inset-0" aria-hidden />
        <HeroBeamBackdrop beams={HERO_BEAMS_FULL} />
        <div className="hero-vignette pointer-events-none absolute inset-0" aria-hidden />

        <div className="relative mx-auto -mt-8 grid w-full max-w-7xl items-center gap-14 lg:grid-cols-[1.05fr_0.95fr]">
        <div className="animate-hero-enter text-center lg:text-left">
          <Link to="/changelog" className="hero-badge group mb-7 inline-flex items-center gap-2.5 rounded-full px-3.5 py-1.5 text-[12.5px] font-medium text-[var(--admin-text-muted)] hover:text-[var(--admin-text)]">
            <span className="hero-live-dot text-emerald-400" aria-hidden />
            <span>Open-source LLM gateway · one binary, every dialect</span>
            <ArrowRight size={13} className="transition-transform duration-150 group-hover:translate-x-0.5" />
          </Link>
          <h1 className="text-5xl font-semibold leading-[1.04] tracking-[-0.03em] text-[var(--admin-text)] sm:text-6xl lg:text-[4.75rem]">
            One gateway,
            <br />
            <span className="hero-gradient-text">every model</span>
          </h1>
          <p className="mx-auto mt-5 max-w-xl text-[15px] leading-relaxed lg:mx-0 text-[var(--admin-text-muted)] sm:text-base">
            wiwi speaks every inbound dialect — OpenAI, Anthropic, Codex CLI — and routes
            through one canonical IR to any provider. Virtual keys, budgets, key pools,
            retries, and live observability, all in one binary.
          </p>
          <div className="mt-9 flex flex-wrap items-center justify-center gap-3 lg:justify-start">
            <div className="relative">
              <div className="hero-cta-ring" aria-hidden />
              <Link to="/signup" className="wiwi-shimmer group inline-flex h-11 items-center justify-center gap-2 rounded-full bg-gradient-to-b from-brand-400 to-brand-700 px-7 text-sm font-medium text-white shadow-lg shadow-brand-600/25 transition-[transform,filter] duration-150 hover:brightness-110 active:scale-[0.98]">
                Get my API key
                <ArrowRight size={15} className="transition-transform duration-150 group-hover:translate-x-0.5" />
              </Link>
            </div>
            <Link to="/playground" className="inline-flex h-11 items-center justify-center gap-2 rounded-[10px] border border-white/[0.08] bg-white/[0.02] px-5 text-sm font-medium text-[var(--admin-text)] transition-colors hover:border-white/[0.14] hover:bg-white/[0.04]">
              <Terminal size={15} /> Try the playground
            </Link>
            <Link to="/docs" className="inline-flex h-11 items-center justify-center gap-2 rounded-[10px] px-5 text-sm font-medium text-[var(--admin-text-muted)] transition-colors hover:bg-white/[0.02] hover:text-[var(--admin-text)]">
              <BookOpen size={15} /> Read the docs
            </Link>
          </div>
          {/* trust indicators */}
          <div className="mt-6 flex flex-wrap items-center justify-center lg:justify-start gap-x-6 gap-y-2 text-[13px] text-[var(--admin-text-muted)]">
            <span className="flex items-center gap-1.5">
              <Check size={14} className="text-emerald-400" /> Bring your own keys — free forever
            </span>
            <span className="flex items-center gap-1.5">
              <Check size={14} className="text-emerald-400" /> No credit card required
            </span>
            <span className="flex items-center gap-1.5">
              <Check size={14} className="text-emerald-400" /> Setup in 30 seconds
            </span>
          </div>
          {/* provider badges */}
          <div className="mt-8 flex flex-wrap items-center justify-center gap-2.5 lg:justify-start">
            <div className="flex items-center gap-2 rounded-full border border-white/[0.06] bg-white/[0.02] px-3.5 py-1.5 transition-colors hover:border-white/[0.12] hover:bg-white/[0.04]">
              <OpenAIIcon className="h-4 w-4" />
              <span className="text-[13px] font-medium text-[var(--admin-text)]">OpenAI</span>
            </div>
            <div className="flex items-center gap-2 rounded-full border border-white/[0.06] bg-white/[0.02] px-3.5 py-1.5 transition-colors hover:border-white/[0.12] hover:bg-white/[0.04]">
              <AnthropicIcon className="h-4 w-4" />
              <span className="text-[13px] font-medium text-[var(--admin-text)]">Anthropic</span>
            </div>
            <div className="flex items-center gap-2 rounded-full border border-white/[0.06] bg-white/[0.02] px-3.5 py-1.5 transition-colors hover:border-white/[0.12] hover:bg-white/[0.04]">
              <GeminiIcon className="h-4 w-4" />
              <span className="text-[13px] font-medium text-[var(--admin-text)]">Gemini</span>
            </div>
            <div className="flex items-center gap-2 rounded-full border border-white/[0.06] bg-white/[0.02] px-3.5 py-1.5 transition-colors hover:border-white/[0.12] hover:bg-white/[0.04]">
              <OpenRouterIcon className="h-4 w-4 text-[#C8FF00]" />
              <span className="text-[13px] font-medium text-[var(--admin-text)]">OpenRouter</span>
            </div>
            <div className="flex items-center gap-2 rounded-full border border-white/[0.06] bg-white/[0.02] px-3.5 py-1.5 transition-colors hover:border-white/[0.12] hover:bg-white/[0.04]">
              <Terminal size={14} className="text-[var(--admin-text-muted)]" />
              <span className="text-[13px] font-medium text-[var(--admin-text)]">OpenAI-compatible</span>
            </div>
            <div className="flex items-center gap-2 rounded-full border border-white/[0.06] bg-white/[0.02] px-3.5 py-1.5 transition-colors hover:border-white/[0.12] hover:bg-white/[0.04]">
              <MoonshotIcon className="h-4 w-4 text-[var(--admin-text)]" />
              <span className="text-[13px] font-medium text-[var(--admin-text)]">Moonshot AI</span>
            </div>
          </div>
        </div>
        <HeroConsole />
        </div>
      </section>

      {/* ══ stats bar ══ */}
      <section className="scroll-reveal grid grid-cols-2 gap-4 sm:grid-cols-4">
        {STATS.map((s) => (
          <div
            key={s.label}
            className="group relative overflow-hidden rounded-2xl border border-[var(--admin-border)] bg-[var(--admin-surface)] px-4 py-6 text-center transition-all duration-200 hover:border-white/[0.12] hover:bg-white/[0.03]"
          >
            <div className="pointer-events-none absolute -top-12 left-1/2 h-24 w-24 -translate-x-1/2 rounded-full bg-brand-500/10 blur-2xl transition-opacity duration-200 group-hover:opacity-150 opacity-0 group-hover:opacity-100" aria-hidden />
            <div className="relative bg-gradient-to-b from-[var(--admin-text)] to-[var(--admin-text-muted)] bg-clip-text text-3xl font-bold tabular-nums text-transparent sm:text-4xl">
              {s.value}
            </div>
            <div className="relative mt-1 text-[13px] text-[var(--admin-text-dim)]">{s.label}</div>
          </div>
        ))}
      </section>

      {/* ══ features (tier 1 — featured cards with glow) ══ */}
      <section className="scroll-reveal relative overflow-hidden py-24 md:py-32">
        {/* Dot grid background */}
        <div
          className="absolute inset-0 pointer-events-none"
          style={{
            backgroundImage: "radial-gradient(circle, var(--admin-border) 1px, transparent 1px)",
            backgroundSize: "20px 20px",
            opacity: 0.4,
          }}
          aria-hidden
        />
        <div className="relative">
          <div className="mb-16">
            <p className="mb-4 text-xs font-semibold uppercase tracking-[0.2em] text-[var(--admin-text-dim)]">Platform Capabilities</p>
            <h2 className="text-4xl font-bold tracking-tight text-[var(--admin-text)] md:text-5xl">
              Everything you need to
              <br />ship with confidence
            </h2>
          </div>

          {/* Tier 1: Featured cards */}
          <div className="mb-8 grid grid-cols-1 gap-6 lg:grid-cols-3">
            {tier1Features.map((feature) => (
              <div key={feature.slug} className="group relative h-full rounded-[1.25rem] border border-[var(--admin-border)] p-2 transition-transform hover:scale-[1.02] md:rounded-[1.5rem] md:p-3">
                {/* Glow ring on hover */}
                <div className="pointer-events-none absolute -inset-px rounded-[inherit] opacity-0 transition-opacity duration-300 group-hover:opacity-100" style={{ background: "radial-gradient(circle at 50% 0%, rgba(59,130,246,0.08), transparent 60%)" }} aria-hidden />
                <div className="relative flex h-full flex-col justify-between gap-6 overflow-hidden rounded-xl border border-[var(--admin-border)] bg-[var(--admin-surface)] p-8 shadow-lg shadow-black/20">
                  <div className="relative flex flex-1 flex-col justify-between gap-4">
                    <div className="w-fit rounded-lg border border-[var(--admin-border)] bg-white/[0.02] p-3">
                      <div className="[&_svg]:h-12 [&_svg]:w-12">{feature.icon}</div>
                    </div>
                    <div className="space-y-3">
                      <h3 className="text-2xl font-bold tracking-tight text-[var(--admin-text)] md:text-3xl">{feature.title}</h3>
                      <p className="text-sm leading-relaxed text-[var(--admin-text-muted)] md:text-base">{feature.description}</p>
                    </div>
                  </div>
                  <div className="flex items-center gap-1 text-sm font-medium text-blue-400">
                    <span>Learn more</span>
                    <ArrowRight className="h-4 w-4 transition-transform group-hover:translate-x-1" />
                  </div>
                </div>
              </div>
            ))}
          </div>

          {/* Tier 2: Compact cards */}
          <div className="grid grid-cols-1 gap-4 sm:grid-cols-2 lg:grid-cols-4">
            {tier2Features.map((feature) => (
              <div key={feature.slug} className="group h-full rounded-xl border border-[var(--admin-border)] bg-[var(--admin-surface)] p-6 transition-all hover:border-[var(--admin-border-hover)] hover:shadow-lg hover:shadow-black/20">
                <div className="flex flex-col gap-3">
                  <div className="w-fit rounded-lg border border-[var(--admin-border)] bg-white/[0.02] p-2">
                    {feature.icon}
                  </div>
                  <h3 className="text-lg font-semibold tracking-tight text-[var(--admin-text)]">{feature.title}</h3>
                  <p className="text-sm leading-relaxed text-[var(--admin-text-muted)]">{feature.description}</p>
                  <div className="mt-auto flex items-center gap-1 text-sm font-medium text-blue-400">
                    <span>Learn more</span>
                    <ArrowRight className="h-4 w-4 transition-transform group-hover:translate-x-1" />
                  </div>
                </div>
              </div>
            ))}
          </div>
        </div>
      </section>

      {/* ══ how it works (animated beam graph) ══ */}
      <div className="scroll-reveal"><GraphSection /></div>

      {/* ══ code example ══ */}
      <section className="scroll-reveal grid grid-cols-1 gap-8 lg:grid-cols-2 lg:gap-12">
        <div className="flex flex-col gap-5">
          <div>
            <span className="admin-label mb-3 block">Integration</span>
            <h2 className="text-3xl font-semibold tracking-[-0.01em] text-[var(--admin-text)] sm:text-4xl">
              Drop-in compatible.
              <br />Zero learning curve.
            </h2>
          </div>
          <p className="text-[15px] leading-relaxed text-[var(--admin-text-muted)]">
            Already using OpenAI&apos;s SDK? Change one line — your base URL — and you&apos;re
            done. Works with any language or framework.
          </p>
          <ul className="space-y-2.5">
            {[
              "Works with OpenAI, Anthropic, and Vercel AI SDKs",
              "Change one line — your base URL",
              "Every request tracked with cost, latency, and token usage",
            ].map((b) => (
              <li key={b} className="flex items-start gap-2.5 text-[14px] text-[var(--admin-text-muted)]">
                <span className="mt-1.5 h-1.5 w-1.5 shrink-0 rounded-full bg-[var(--admin-text-dim)]" />
                <span>{b}</span>
              </li>
            ))}
          </ul>
          <div className="mt-2 flex flex-wrap gap-3">
            <Link to="/docs" className="inline-flex h-10 items-center gap-2 rounded-[10px] border border-white/[0.08] bg-white/[0.02] px-5 text-[13px] font-medium text-[var(--admin-text)] transition-colors hover:bg-white/[0.04]">
              <BookOpen size={14} /> Read the docs
            </Link>
            <Link to="/playground" className="inline-flex h-10 items-center gap-2 rounded-[10px] px-5 text-[13px] font-medium text-[var(--admin-text-muted)] transition-colors hover:text-[var(--admin-text)]">
              <Terminal size={14} /> Try playground
            </Link>
          </div>
        </div>
        <div className="lg:sticky lg:top-24 lg:self-start">
          <div className="absolute -inset-4 rounded-3xl bg-blue-500/5 blur-2xl" aria-hidden />
          <div className="relative">
            <CodeTabs />
          </div>
        </div>
      </section>

      {/* ══ reliability ══ */}
      <section className="scroll-reveal relative py-20 sm:py-28">
        <div aria-hidden className="absolute top-0 left-0 right-0 h-px bg-gradient-to-r from-transparent via-[var(--admin-border)] to-transparent" />
        <div className="mx-auto grid max-w-6xl items-center gap-12 lg:grid-cols-[1fr_1.15fr] lg:gap-16">
          {/* copy */}
          <div>
            <div className="mb-6 inline-flex items-center gap-2 rounded-full border border-emerald-500/30 bg-emerald-500/10 px-4 py-1.5">
              <span className="relative flex h-2 w-2">
                <span className="absolute inline-flex h-full w-full animate-ping rounded-full bg-emerald-500 opacity-75" />
                <span className="relative inline-flex h-2 w-2 rounded-full bg-emerald-500" />
              </span>
              <span className="font-mono text-xs tracking-wider text-emerald-400">RELIABILITY</span>
            </div>
            <h2 className="mb-4 text-3xl font-bold tracking-tight text-[var(--admin-text)] sm:text-4xl lg:text-5xl">
              Providers fail.{" "}
              <span className="text-[var(--admin-text-muted)]">Your requests don&apos;t have to.</span>
            </h2>
            <p className="max-w-xl text-lg leading-relaxed text-[var(--admin-text-muted)]">
              A throttled key or a flaky deployment is handled inside the gateway: back off, reroute,
              and record every attempt — so your app sees one clean response.
            </p>

            <ul className="mt-8 grid gap-3 sm:grid-cols-2">
              {[
                { icon: Layers, title: "Key pools", body: "Weighted round-robin across keys." },
                { icon: Timer, title: "Cooldowns", body: "Failing keys are benched, not hammered." },
                { icon: GitBranch, title: "Fallbacks", body: "Chains pick the next healthy route." },
                { icon: HeartPulse, title: "Health healer", body: "Opt-in probes restore keys early." },
              ].map(({ icon: Icon, title, body }) => (
                <li
                  key={title}
                  className="group flex items-start gap-3 rounded-xl border border-[var(--admin-border)] bg-[var(--admin-surface)] p-3.5 transition-colors duration-300 hover:border-emerald-500/40"
                >
                  <span className="flex h-8 w-8 shrink-0 items-center justify-center rounded-lg border border-emerald-500/30 bg-emerald-500/5 text-emerald-400 transition-transform duration-300 group-hover:scale-110">
                    <Icon size={15} aria-hidden />
                  </span>
                  <span>
                    <span className="block text-[14px] font-semibold text-[var(--admin-text)]">{title}</span>
                    <span className="block text-[12.5px] leading-snug text-[var(--admin-text-muted)]">{body}</span>
                  </span>
                </li>
              ))}
            </ul>

            <Link
              to="/reliability"
              className="mt-8 inline-flex items-center gap-1.5 text-sm font-medium text-emerald-400 transition-colors hover:text-emerald-300"
            >
              How recovery works <ArrowRight size={14} />
            </Link>
          </div>

          {/* attempt trace */}
          <div className="relative">
            <div aria-hidden className="absolute -inset-4 rounded-3xl bg-emerald-500/5 blur-2xl" />
            <InView className="relative overflow-hidden rounded-2xl border border-[var(--admin-border)] bg-[var(--admin-surface)] shadow-[0_24px_60px_-24px_rgba(16,185,129,0.25)]">
              <div className="flex items-center justify-between border-b border-[var(--admin-border)] px-5 py-3">
                <div className="flex items-center gap-2 font-mono text-[12px]">
                  <span className="rounded bg-blue-500/10 px-1.5 py-0.5 text-blue-400">POST</span>
                  <span className="text-[var(--admin-text)]">/v1/chat/completions</span>
                </div>
                <span className="font-mono text-[11px] text-[var(--admin-text-dim)]">req_8f2c…a91</span>
              </div>

              <ol className="relative px-5 py-5">
                <span aria-hidden className="absolute left-[33px] top-8 bottom-8 w-px bg-gradient-to-b from-amber-500/40 via-red-500/40 to-emerald-500/60" />
                {[
                  { n: 1, route: "openai · key-a", code: "429", note: "rate limited → cooldown 30s", ms: "118ms", tone: "amber" },
                  { n: 2, route: "openai · key-b", code: "503", note: "upstream error → fallback", ms: "342ms", tone: "red" },
                  { n: 3, route: "azure · gpt-4o-eu", code: "200", note: "served by fallback deployment", ms: "806ms", tone: "emerald" },
                ].map((a) => {
                  const tone = {
                    amber: "border-amber-500/40 text-amber-400 bg-amber-500/10",
                    red: "border-red-500/40 text-red-400 bg-red-500/10",
                    emerald: "border-emerald-500/50 text-emerald-400 bg-emerald-500/10",
                  }[a.tone as "amber" | "red" | "emerald"];
                  return (
                    <li key={a.n} className="rel-attempt relative flex items-start gap-4 py-2.5" style={{ "--i": a.n - 1 } as CSSProperties}>
                      <span className={`relative z-10 flex h-7 w-7 shrink-0 items-center justify-center rounded-full border bg-[var(--admin-surface)] font-mono text-[11px] ${tone}`}>
                        {a.n}
                      </span>
                      <div className="min-w-0 flex-1 rounded-lg border border-[var(--admin-border)] bg-white/[0.015] px-3.5 py-2.5">
                        <div className="flex items-center justify-between gap-3">
                          <span className="truncate font-mono text-[12.5px] text-[var(--admin-text)]">{a.route}</span>
                          <span className={`rounded-md border px-1.5 py-0.5 font-mono text-[11px] ${tone}`}>{a.code}</span>
                        </div>
                        <div className="mt-1 flex items-center justify-between gap-3 text-[12px]">
                          <span className="truncate text-[var(--admin-text-muted)]">{a.note}</span>
                          <span className="font-mono text-[var(--admin-text-dim)]">{a.ms}</span>
                        </div>
                      </div>
                    </li>
                  );
                })}
              </ol>

              <div className="rel-attempt border-t border-[var(--admin-border)] px-5 py-4" style={{ "--i": 3 } as CSSProperties}>
                <div className="mb-3 flex h-1.5 overflow-hidden rounded-full bg-white/[0.04]" aria-hidden>
                  <span className="rel-seg w-[9%] bg-amber-500/70" style={{ "--i": 0 } as CSSProperties} />
                  <span className="rel-seg w-[27%] bg-red-500/70" style={{ "--i": 1 } as CSSProperties} />
                  <span className="rel-seg w-[64%] bg-emerald-500/80" style={{ "--i": 2 } as CSSProperties} />
                </div>
                <div className="flex flex-wrap items-center justify-between gap-2 font-mono text-[11.5px]">
                  <span className="text-[var(--admin-text-muted)]">3 attempts · 1.27s total</span>
                  <span className="inline-flex items-center gap-1.5 text-emerald-400">
                    <span className="h-1.5 w-1.5 rounded-full bg-emerald-400" /> client saw: 200 OK
                  </span>
                </div>
              </div>
            </InView>
          </div>
        </div>
      </section>

      {/* ══ pricing ══ */}
      <section className="scroll-reveal relative py-20 md:py-28">
        <div className="absolute top-0 left-0 right-0 h-px bg-gradient-to-r from-transparent via-[var(--admin-border)] to-transparent" />
        <div className="mb-12 text-center">
          <p className="mb-4 text-xs font-semibold uppercase tracking-[0.2em] text-[var(--admin-text-dim)]">Pricing</p>
          <h2 className="text-3xl font-bold tracking-tight text-[var(--admin-text)] md:text-4xl lg:text-5xl">
            One build. No platform fee.
          </h2>
          <p className="mx-auto mt-4 max-w-2xl text-lg text-[var(--admin-text-muted)]">
            No seats, no minimums, no token markup. You pay your providers; the gateway is yours to run.
          </p>
        </div>
        <div className="mx-auto grid max-w-5xl grid-cols-1 gap-4 md:grid-cols-2">
          {PRICING.map((p) => {
            const Icon = p.icon;
            return (
              <div key={p.name} className="group rounded-xl border border-[var(--admin-border)] bg-[var(--admin-surface)] p-6 transition-all duration-300 hover:border-blue-500/30 hover:shadow-lg hover:shadow-blue-500/5">
                <div className={`mb-4 flex h-10 w-10 items-center justify-center rounded-lg border border-[var(--admin-border)] transition-colors group-hover:border-blue-500/30 group-hover:bg-blue-500/5 ${p.featured ? "bg-blue-500/10" : "bg-white/[0.02]"}`}>
                  <Icon className={`h-5 w-5 transition-colors group-hover:text-blue-400 ${p.featured ? "text-blue-400" : "text-[var(--admin-text-dim)]"}`} />
                </div>
                <div className="mb-1.5 flex items-baseline justify-between gap-2">
                  <h3 className="text-base font-semibold tracking-tight text-[var(--admin-text)]">{p.name}</h3>
                  <span className="font-mono text-sm font-semibold text-blue-400">{p.price}</span>
                </div>
                <p className="text-sm leading-relaxed text-[var(--admin-text-muted)]">{p.description}</p>
              </div>
            );
          })}
        </div>
        <div className="mt-8 text-center">
          <Link to="/pricing" className="inline-flex items-center gap-1.5 text-sm font-medium text-[var(--admin-text-muted)] transition-colors hover:text-[var(--admin-text)]">
See pricing and support <ArrowRight size={14} />
          </Link>
        </div>
      </section>

      {/* ══ comparison table ══ */}
      <section className="scroll-reveal">
        <div className="mb-8 flex flex-col gap-4 sm:flex-row sm:items-end sm:justify-between">
          <div>
            <span className="admin-label mb-3 block">Compare</span>
            <h2 className="text-3xl font-semibold tracking-[-0.01em] text-[var(--admin-text)] sm:text-4xl">
              How wiwi compares
            </h2>
            <p className="mt-3 max-w-xl text-[14px] text-[var(--admin-text-muted)]">
              The only gateway that speaks all three client dialects, runs on your hardware, and never marks up a token.
            </p>
          </div>
          <div className="flex items-center gap-4 font-mono text-[11px] uppercase tracking-wider text-[var(--admin-text-dim)]">
            <span className="inline-flex items-center gap-1.5"><Check size={12} className="text-emerald-400" aria-hidden /> Supported</span>
            <span className="inline-flex items-center gap-1.5"><Minus size={12} aria-hidden /> Not offered</span>
          </div>
        </div>
        <Card className="overflow-x-auto p-0">
          <table className="w-full min-w-[560px] border-separate border-spacing-0 text-left text-[13px]">
            <caption className="sr-only">Feature comparison of wiwi, OpenRouter, LiteLLM and Portkey</caption>
            <thead>
              <tr>
                <th scope="col" className="sticky left-0 z-10 border-b border-[var(--admin-border)] bg-[var(--admin-surface)] px-5 py-4 font-mono text-[11px] font-medium uppercase tracking-wider text-[var(--admin-text-dim)]">Feature</th>
                <th scope="col" className="border-b border-blue-400/30 bg-blue-500/[0.06] px-5 py-4 text-center">
                  <span className="text-[14px] font-semibold text-blue-300">wiwi</span>
                  <span className="mt-0.5 block font-mono text-[10px] font-normal uppercase tracking-wider text-blue-300/60">
                    {COMPARISON.filter((r) => r.wiwi).length}/{COMPARISON.length}
                  </span>
                  <span aria-hidden className="mx-auto mt-2 block h-[3px] w-14 overflow-hidden rounded-full bg-blue-400/10">
                    <span
                      className="cmp-meter-fill block h-full rounded-full bg-blue-400"
                      style={{ "--cmp-score": COMPARISON.filter((r) => r.wiwi).length / COMPARISON.length } as CSSProperties}
                    />
                  </span>
                </th>
                {(["openrouter", "litellm", "portkey"] as const).map((k) => (
                  <th key={k} scope="col" className="border-b border-[var(--admin-border)] px-5 py-4 text-center">
                    <span className="text-[13px] font-medium text-[var(--admin-text-muted)]">
                      {{ openrouter: "OpenRouter", litellm: "LiteLLM", portkey: "Portkey" }[k]}
                    </span>
                    <span className="mt-0.5 block font-mono text-[10px] font-normal uppercase tracking-wider text-[var(--admin-text-dim)]">
                      {COMPARISON.filter((r) => r[k]).length}/{COMPARISON.length}
                    </span>
                    <span aria-hidden className="mx-auto mt-2 block h-[3px] w-14 overflow-hidden rounded-full bg-white/[0.05]">
                      <span
                        className="cmp-meter-fill block h-full rounded-full bg-[var(--admin-text-dim)]"
                        style={{ "--cmp-score": COMPARISON.filter((r) => r[k]).length / COMPARISON.length } as CSSProperties}
                      />
                    </span>
                  </th>
                ))}
              </tr>
            </thead>
            <tbody>
              {(() => {
                // Rank rows by how many rivals share the feature: what sets wiwi
                // apart leads, table stakes trail. Derived from data, not curated.
                const rivals = (r: (typeof COMPARISON)[number]) =>
                  [r.openrouter, r.litellm, r.portkey].filter(Boolean).length;
                const rows = [...COMPARISON].sort((a, b) => rivals(a) - rivals(b));
                const firstStake = rows.findIndex((r) => rivals(r) === 3);
                return rows.map((row, i) => {
                  const last = i === rows.length - 1;
                  const n = rivals(row);
                  const cell = last ? "" : "border-b border-[var(--admin-border)]";
                  const group =
                    i === 0 || i === firstStake ? (
                      <tr key={`g-${i}`} aria-hidden>
                        <td colSpan={5} className={`px-5 pb-2 font-mono text-[10px] uppercase tracking-[0.18em] text-[var(--admin-text-dim)] ${i === 0 ? "pt-5" : "border-t border-[var(--admin-border)] pt-6"}`}>
                          {i === 0 ? "Where it differs" : "Table stakes — everyone ships these"}
                        </td>
                      </tr>
                    ) : null;
                  const stake = n === 3;
                  return [
                    group,
                    <tr key={row.feature} className="cmp-row transition-colors hover:bg-white/[0.02]">
                      <th scope="row" className={`sticky left-0 z-10 bg-[var(--admin-surface)] px-5 py-3.5 font-normal ${cell}`}>
                        <span className="flex items-center gap-3">
                          <span className="font-mono text-[10px] tabular-nums text-[var(--admin-text-dim)]">{String(i + 1).padStart(2, "0")}</span>
                          <span className={stake ? "text-[var(--admin-text-muted)]" : "text-[var(--admin-text)]"}>{row.feature}</span>
                          {n === 0 && (
                            <span className="rounded border border-blue-400/30 px-1.5 py-px font-mono text-[9px] uppercase tracking-wider text-blue-300">only wiwi</span>
                          )}
                        </span>
                      </th>
                      <td className={`bg-blue-500/[0.06] px-5 py-3.5 text-center ${last ? "" : "border-b border-blue-400/10"}`}><CheckIcon yes={row.wiwi} strong={!stake} /></td>
                      <td className={`px-5 py-3.5 text-center ${cell}`}><CheckIcon yes={row.openrouter} /></td>
                      <td className={`px-5 py-3.5 text-center ${cell}`}><CheckIcon yes={row.litellm} /></td>
                      <td className={`px-5 py-3.5 text-center ${cell}`}><CheckIcon yes={row.portkey} /></td>
                    </tr>,
                  ];
                });
              })()}
            </tbody>
          </table>
        </Card>
        <p className="mt-3 text-[12px] text-[var(--admin-text-dim)] sm:hidden">Swipe the table sideways to see every gateway.</p>
      </section>

      {/* ══ FAQ ══ */}
      <section className="scroll-reveal">
        <div className="grid grid-cols-1 gap-10 lg:grid-cols-5">
          <div className="lg:col-span-2">
            <span className="admin-label mb-3 block">FAQ</span>
            <h2 className="text-3xl font-semibold tracking-[-0.01em] text-[var(--admin-text)] sm:text-4xl">
              Common questions
            </h2>
            <p className="mt-3 text-[14px] text-[var(--admin-text-muted)]">
              Everything you need to know about the gateway, providers, and getting started.
            </p>
          </div>
          <div className="space-y-2 lg:col-span-3">
            {FAQ.map((item, i) => (
              <details key={i} className="group rounded-[12px] border border-[var(--admin-border)] bg-[var(--admin-surface)] px-5 py-4 transition-colors hover:border-[var(--admin-border-hover)]">
                <summary className="flex cursor-pointer items-center justify-between gap-4 text-[15px] font-medium text-[var(--admin-text)] marker:content-none">
                  {item.q}
                  <ChevronDown size={18} className="shrink-0 text-[var(--admin-text-dim)] transition-transform group-open:rotate-180" />
                </summary>
                <p className="mt-3 border-l-2 border-white/[0.06] pl-4 text-[14px] leading-relaxed text-[var(--admin-text-muted)]">{item.a}</p>
              </details>
            ))}
          </div>
        </div>
      </section>

      {/* ══ enterprise showcase ══ */}
      <EnterpriseShowcase />

      {/* ══ final CTA ══ */}
      <QuickstartBand
        id="quickstart"
        index="02"
        eyebrow="quickstart"
        title={
          <>
            Clone it.
            <br />
            <span className="text-[var(--admin-text-muted)]">Run it. </span>
            <span className="text-brand-400">Route it.</span>
          </>
        }
        body="No signup wall, hosted control plane, or billing flow between you and the binary. The default SQLite build is ready for a local machine in minutes; Postgres is there when you need shared state."
        primary={{ label: "Read the quickstart", to: "/docs" }}
        secondary={{ label: "Create hosted account", to: "/signup" }}
        tertiary={{ label: "GitHub", href: "https://github.com/shinmentakezo07/wiwia" }}
        steps={SETUP_STEPS}
        motto={
          <>
            Your keys. Your logs. Your infrastructure.{" "}
            <span className="text-[var(--admin-text-muted)]">MIT throughout.</span>
          </>
        }
      />
    </div>
  );
}
