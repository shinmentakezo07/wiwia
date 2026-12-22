// The import half of the log-CSV round trip — data hook only.
//
// `useImportedCsv` picks a previously exported CSV back up and merges its
// rows into page state. Two properties matter and are deliberate:
//
//   • Importing never writes to the gateway. Rows are held in page state for
//     as long as the tab is open and are gone on reload. An operator who
//     imports a file to *read* old history should not have to wonder whether
//     it mutated anything.
//
// The button and notice that render this state live in
// `components/ImportedLogsCsv.tsx`; this module is hooks-only so pages that
// just want the state don't pull components in.

import { useState } from "react";
import { fmtInt } from "@/lib/format";
import { logsFromCsv, mergeLogs } from "@/lib/csv";
import type { AlertTone } from "@/components/ui";
import type { RequestLogEntry } from "@/api/types";

/** Guard against a browser-locking file: past this, parsing blocks the main
 *  thread long enough to look like a crash. A log export of any real gateway
 *  is orders of magnitude smaller. */
const MAX_IMPORT_BYTES = 32 * 1024 * 1024;

/** Imported rows plus whatever the last import attempt wants to say. */
export interface ImportedCsv {
  rows: RequestLogEntry[];
  note: string | null;
  tone: AlertTone;
  busy: boolean;
  /** Read the picked file and add its rows to `rows`. */
  importFile: (file: File) => Promise<void>;
  /** Drop every imported row and the notice. */
  clear: () => void;
}

export function useImportedCsv(): ImportedCsv {
  const [rows, setRows] = useState<RequestLogEntry[]>([]);
  const [note, setNote] = useState<string | null>(null);
  const [tone, setTone] = useState<AlertTone>("info");
  const [busy, setBusy] = useState(false);

  const clear = () => {
    setRows([]);
    setNote(null);
  };

  const importFile = async (file: File) => {
    setBusy(true);
    try {
      if (file.size > MAX_IMPORT_BYTES) {
        setTone("danger");
        setNote(
          `${file.name} is ${fmtInt(Math.round(file.size / (1024 * 1024)))} MB — too ` +
            `large to parse in the browser. Split it, or export a narrower time range.`,
        );
        return;
      }
      const parsed = logsFromCsv(await file.text());
      // Appending, not replacing: an operator stitching together two exports
      // should not have to re-pick the first one. `mergeLogs` drops the rows
      // a previous file already contributed.
      const merged = mergeLogs(rows, parsed.rows);
      const added = merged.length - rows.length;
      setRows(merged);
      setTone(parsed.skipped > 0 ? "warning" : "info");
      setNote(
        added === 0
          ? `Nothing new in ${file.name} — every row was already imported.`
          : `Read ${fmtInt(added)} row${added === 1 ? "" : "s"} from ${file.name}` +
            (parsed.skipped > 0
              ? `; skipped ${fmtInt(parsed.skipped)} row${
                  parsed.skipped === 1 ? "" : "s"
                } with no readable \`time\`.`
              : "."),
      );
    } catch (e) {
      setTone("danger");
      setNote(`Import failed: ${e instanceof Error ? e.message : String(e)}`);
    } finally {
      setBusy(false);
    }
  };

  return { rows, note, tone, busy, importFile, clear };
}
