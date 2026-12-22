// The rendering half of the log-CSV import: the "Import CSV" button and the
// result notice. The state hook (useImportedCsv) lives in
// ./imported-csv-hooks.ts; importing never writes to the gateway — rows are
// held in page state and are gone on reload.

import { useRef } from "react";
import type { ChangeEvent } from "react";
import { FileUp, X } from "lucide-react";
import { Alert, Button } from "@/components/ui";
import { fmtInt } from "@/lib/format";
import type { ImportedCsv } from "./imported-csv-hooks";

/** The "Import CSV" control. Sits next to the matching Export button; the
 *  `<input>` stays hidden and is driven by the button so the tap target is a
 *  real 44px-tall button rather than a bare file input. */
export function ImportCsvButton(props: { csv: ImportedCsv }) {
  const { csv } = props;
  const fileRef = useRef<HTMLInputElement>(null);
  return (
    <>
      <Button
        variant="outline"
        // 44px tap target on phones; the console's default 36px button is fine
        // for a mouse and short for a thumb.
        className="min-h-11 sm:min-h-0"
        disabled={csv.busy}
        onClick={() => fileRef.current?.click()}
      >
        <FileUp size={14} /> {csv.busy ? "Reading…" : "Import CSV"}
      </Button>
      <input
        ref={fileRef}
        type="file"
        accept=".csv,text/csv"
        className="hidden"
        onChange={(e: ChangeEvent<HTMLInputElement>) => {
          const f = e.target.files?.[0];
          if (f) void csv.importFile(f);
          e.target.value = ""; // re-picking the same file must re-fire
        }}
      />
    </>
  );
}

/** What the import did, and the way back out of it.
 *
 *  `scopeNote` is supplied by the page when its own filters hide part of the
 *  imported set — e.g. Usage's range selector — so the count on screen is never
 *  silently smaller than the count in the file. */
export function ImportedCsvNotice(props: {
  csv: ImportedCsv;
  scopeNote?: string | null;
}) {
  const { csv, scopeNote } = props;
  if (!csv.note && csv.rows.length === 0) return null;

  const n = csv.rows.length;
  return (
    <Alert
      tone={n > 0 ? "info" : csv.tone}
      action={
        n > 0 ? (
          <Button variant="ghost" className="min-h-11 sm:min-h-0" onClick={csv.clear}>
            <X size={13} /> Clear imported rows
          </Button>
        ) : null
      }
    >
      {n > 0 && (
        <div>
          <span className="font-medium">
            {fmtInt(n)} imported row{n === 1 ? "" : "s"}
          </span>{" "}
          are merged into this view. Nothing was written to the gateway — imported rows
          live in this tab only, and a row the server still holds is not counted twice.
          {scopeNote && <span className="mt-1 block opacity-80">{scopeNote}</span>}
        </div>
      )}
      {csv.note && (n > 0 ? <div className="mt-1 opacity-80">{csv.note}</div> : null)}
    </Alert>
  );
}