import React from "react";
import ReactMarkdown, { type Components } from "react-markdown";
import { openUrl } from "@tauri-apps/plugin-opener";
import { readTasks } from "@/lib/markdownTasks";

interface MarkdownContentProps {
  markdown: string;
  /** Written by a language model: links and pictures become plain text, and
   * "- [ ]" items become boxes that report the line they are on. */
  onTick?: (line: number) => void;
}

const allowedElements = [
  "a",
  "blockquote",
  "br",
  "code",
  "em",
  "h1",
  "h2",
  "h3",
  "hr",
  "img",
  "li",
  "ol",
  "p",
  "pre",
  "strong",
  "ul",
];

const isSafeUrl = (url: string) => {
  try {
    const parsed = new URL(url);
    return ["http:", "https:", "mailto:"].includes(parsed.protocol);
  } catch {
    return false;
  }
};

const openSafeUrl = async (url: string) => {
  if (!isSafeUrl(url)) return;

  try {
    await openUrl(url);
  } catch (error) {
    console.error("Failed to open release note link:", error);
  }
};

const isSafeImageSrc = (src: string) => {
  if (!src.startsWith("/release-notes/")) return false;
  if (src.includes("\\") || src.includes("..")) return false;

  return true;
};

const components: Components = {
  h1: ({ children }) => (
    <h3 className="text-base font-medium leading-snug text-text">{children}</h3>
  ),
  h2: ({ children }) => (
    <h3 className="text-base font-medium leading-snug text-text">{children}</h3>
  ),
  h3: ({ children }) => (
    <h3 className="text-sm font-medium leading-snug text-text">{children}</h3>
  ),
  p: ({ children }) => (
    <p className="text-sm leading-relaxed text-text/80">{children}</p>
  ),
  ul: ({ children }) => (
    <ul className="list-disc space-y-1 ps-5 text-sm leading-relaxed text-text/80">
      {children}
    </ul>
  ),
  li: ({ children }) => (
    <li className="pl-1 marker:text-text/50">{children}</li>
  ),
  ol: ({ children }) => (
    <ol className="list-decimal space-y-1 ps-5 text-sm leading-relaxed text-text/80">
      {children}
    </ol>
  ),
  br: () => <br />,
  hr: () => <hr className="border-mid-gray/20" />,
  img: ({ alt, src }) => {
    if (!src || !isSafeImageSrc(src)) return null;

    return (
      <img
        src={src}
        alt={alt ?? ""}
        loading="lazy"
        decoding="async"
        className="mx-auto block max-h-72 max-w-full object-contain"
      />
    );
  },
  blockquote: ({ children }) => (
    <blockquote className="border-s-2 border-logo-primary/50 ps-3 text-sm leading-relaxed text-text/70">
      {children}
    </blockquote>
  ),
  code: ({ children, className }) => {
    const isBlock = className?.startsWith("language-");

    if (isBlock) {
      return (
        <code className="block whitespace-pre font-mono text-xs">
          {children}
        </code>
      );
    }

    return (
      <code className="rounded bg-mid-gray/10 px-1 py-0.5 font-mono text-[0.85em]">
        {children}
      </code>
    );
  },
  pre: ({ children }) => (
    <pre className="overflow-x-auto rounded-md bg-mid-gray/10 p-3 text-xs leading-relaxed text-text/80">
      {children}
    </pre>
  ),
  a: ({ children, href }) => {
    if (!href || !isSafeUrl(href)) {
      return <>{children}</>;
    }

    return (
      <a
        href={href}
        rel="noreferrer"
        onClick={(event) => {
          event.preventDefault();
          void openSafeUrl(href);
        }}
        className="text-logo-primary underline decoration-logo-primary/40 underline-offset-2 hover:decoration-logo-primary"
      >
        {children}
      </a>
    );
  },
};

const plainElements = allowedElements.filter(
  (element) => element !== "a" && element !== "img",
);

export const MarkdownContent: React.FC<MarkdownContentProps> = ({
  markdown,
  onTick,
}) => {
  if (onTick) {
    const { shown, tasks } = readTasks(markdown);
    return (
      <div className="space-y-3">
        <ReactMarkdown
          allowedElements={plainElements}
          unwrapDisallowed
          components={{
            ...components,
            li: ({ children, node }) => {
              const line = (node?.position?.start.line ?? 0) - 1;
              const done = tasks.get(line);
              if (done === undefined) {
                return <li className="pl-1 marker:text-text/50">{children}</li>;
              }
              return (
                <li className="-ms-5 list-none">
                  <label className="flex cursor-pointer items-start gap-2">
                    <input
                      type="checkbox"
                      className="mt-1 accent-logo-primary"
                      checked={done}
                      onChange={() => onTick(line)}
                    />
                    <span className={done ? "line-through opacity-60" : ""}>
                      {children}
                    </span>
                  </label>
                </li>
              );
            },
          }}
          skipHtml
        >
          {shown}
        </ReactMarkdown>
      </div>
    );
  }
  return (
    <div className="space-y-3">
      <ReactMarkdown
        allowedElements={allowedElements}
        components={components}
        skipHtml
      >
        {markdown}
      </ReactMarkdown>
    </div>
  );
};
