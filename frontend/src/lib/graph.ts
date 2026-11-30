/**
 * The graph of a workflow on the canvas: a task is a node, an input
 * `<task>.<port>` an edge from that task labelled with the port.
 *
 * The layout is layered without a layout library: a task without inputs is in
 * the first column, any other one column after the deepest task it reads; the
 * tasks of a column are rows 200 apart in the order of the workflow, centered
 * on y = 0, so that the columns line up on their middle like the mockup's. Two
 * columns are at least `COLUMN_PX` apart, and further when an edge between
 * them needs the room to carry its label on the edge (`labelGap`).
 */
import type { TaskState, Workflow } from "../api/client";
import { estimateLabelText, labelBox, labelGap } from "./edge-geometry";

/** The width of a node of the canvases (`w-64`). */
export const NODE_PX = 256;
/** The least distance of two columns, a node and its edges. */
export const COLUMN_PX = 320;
/**
 * The smallest zoom of the canvases, small enough that the view fits a
 * workflow of several columns with its padding on a phone (390 px).
 */
export const MIN_ZOOM = 0.1;
/** The distance of two rows, a node with its worker bars and some air. */
export const ROW_PX = 200;

/** A task on the canvas. */
export interface GraphNode {
  id: string;
  position: { x: number; y: number };
  data: { taskId: string; type: string };
}

/** An input of a task on the canvas, from the task it reads. */
export interface GraphEdge {
  id: string;
  source: string;
  target: string;
  label: string;
}

/** The task and the port of an input `<task>.<port>`; a task id has no dot, a port may. */
function parseInput(input: string): { task: string; port: string } {
  const dot = input.indexOf(".");
  return dot === -1 ? { task: input, port: "" } : { task: input.slice(0, dot), port: input.slice(dot + 1) };
}

/** The nodes and edges of a workflow; an input of an unknown task (which the service refuses) is left out. */
export function layout(workflow: Workflow): { nodes: GraphNode[]; edges: GraphEdge[] } {
  const tasks = new Map(workflow.tasks.map((task) => [task.id, task]));
  const sources = (id: string): string[] =>
    Object.values(tasks.get(id)?.inputs ?? {})
      .map((input) => parseInput(input).task)
      .filter((task) => tasks.has(task));

  const depths = new Map<string, number>();
  const depth = (id: string, path: ReadonlySet<string>): number => {
    const known = depths.get(id);
    if (known !== undefined) return known;
    // a cycle, which the service refuses, does not loop
    const inputs = sources(id).filter((task) => !path.has(task));
    const next = new Set(path).add(id);
    const value = inputs.length === 0 ? 0 : 1 + Math.max(...inputs.map((task) => depth(task, next)));
    depths.set(id, value);
    return value;
  };

  const columns = new Map<number, string[]>();
  for (const task of workflow.tasks) {
    const column = depth(task.id, new Set());
    columns.set(column, [...(columns.get(column) ?? []), task.id]);
  }
  const rows = new Map<string, { row: number; of: number }>();
  for (const ids of columns.values()) ids.forEach((id, row) => rows.set(id, { row, of: ids.length }));

  const edges = workflow.tasks.flatMap((task) =>
    Object.entries(task.inputs ?? {}).flatMap(([name, input]): GraphEdge[] => {
      const { task: source, port } = parseInput(input);
      if (!tasks.has(source)) return [];
      return [{ id: `${source}.${port}->${task.id}.${name}`, source, target: task.id, label: port }];
    }),
  );

  // the room after a column: the edges to the next column carry their labels on the edge
  const gaps = new Map<number, number>();
  for (const edge of edges) {
    const column = depths.get(edge.source) ?? 0;
    if ((depths.get(edge.target) ?? 0) !== column + 1) continue;
    const gap = labelGap(labelBox(estimateLabelText(edge.label)));
    gaps.set(column, Math.max(gaps.get(column) ?? 0, gap));
  }
  const xs = [0];
  const deepest = Math.max(0, ...depths.values());
  for (let column = 0; column < deepest; column += 1) {
    xs.push((xs[column] ?? 0) + Math.max(COLUMN_PX, NODE_PX + (gaps.get(column) ?? 0)));
  }

  const nodes = workflow.tasks.map((task): GraphNode => {
    const { row, of } = rows.get(task.id) ?? { row: 0, of: 1 };
    return {
      id: task.id,
      position: { x: xs[depths.get(task.id) ?? 0] ?? 0, y: (row - (of - 1) / 2) * ROW_PX },
      data: { taskId: task.id, type: task.type },
    };
  });
  return { nodes, edges };
}

/** How an edge is drawn: its color, whether it is dashed or animated. */
export interface EdgeLook {
  stroke: string;
  dash: string | undefined;
  animated: boolean;
}

const FLOWING: ReadonlySet<TaskState> = new Set<TaskState>(["queued", "running", "preempted", "retrying"]);

/**
 * The look of an edge by the states of its tasks, as in the mockup: blue and
 * animated while the output feeds a task at work, green once both are done,
 * red dashed from a failed task, gray dashed otherwise.
 */
export function edgeLook(source: TaskState | undefined, target: TaskState | undefined): EdgeLook {
  if (source === "done" && target !== undefined && FLOWING.has(target)) {
    return { stroke: "var(--color-accent-mark)", dash: undefined, animated: true };
  }
  if (source === "done" && target === "done") return { stroke: "var(--color-success-mark)", dash: undefined, animated: false };
  if (source === "failed") return { stroke: "var(--color-danger-mark)", dash: "6 5", animated: false };
  return { stroke: "var(--color-edge)", dash: "6 5", animated: false };
}
