/** A list item that starts with a box: the part before it, the box, a space. */
const TASK = /^(\s*(?:[-*+]|\d+[.)])\s+)\[([ xX])\]\s+/;

/** The markdown without its boxes, and whether each was ticked, by line. */
export const readTasks = (
  markdown: string,
): { shown: string; tasks: Map<number, boolean> } => {
  const tasks = new Map<number, boolean>();
  const shown = markdown
    .split("\n")
    .map((text, line) => {
      const task = TASK.exec(text);
      if (!task) return text;
      tasks.set(line, task[2] !== " ");
      return task[1] + text.slice(task[0].length);
    })
    .join("\n");
  return { shown, tasks };
};

/** The markdown with the box on this line ticked, or no longer. */
export const toggleTask = (markdown: string, line: number): string =>
  markdown
    .split("\n")
    .map((text, index) =>
      index === line
        ? text.replace(
            TASK,
            (_, before: string, box: string) =>
              `${before}[${box === " " ? "x" : " "}] `,
          )
        : text,
    )
    .join("\n");
