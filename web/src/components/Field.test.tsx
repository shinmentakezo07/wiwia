import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import { Field, Input, NumberInput, Select } from "./ui";

function labelledSpanId(html: string): string {
  const spanId = /<span id="([^"]+)" class="[^"]*admin-label/.exec(html)?.[1];
  expect(spanId, "Field renders a labelled span with an id").toBeTruthy();
  return spanId as string;
}

describe("Field", () => {
  it("labels an Input through aria-labelledby, not a wrapping <label>", () => {
    const html = renderToStaticMarkup(
      <Field label="Display name">
        <Input value="abc" readOnly />
      </Field>,
    );
    expect(html).not.toContain("<label");
    expect(html).toContain(`aria-labelledby="${labelledSpanId(html)}"`);
  });

  it("labels a Select child too (Select must forward the wiring)", () => {
    const html = renderToStaticMarkup(
      <Field label="Metric">
        <Select value="x" onChange={() => undefined} options={[{ value: "x", label: "X" }]} />
      </Field>,
    );
    expect(html).not.toContain("<label");
    expect(html).toContain(`aria-labelledby="${labelledSpanId(html)}"`);
  });

  it("wires NumberInput through its rest-spread onto the inner input", () => {
    const html = renderToStaticMarkup(
      <Field label="Weight">
        <NumberInput value="1" onChange={() => undefined} suffix="w" />
      </Field>,
    );
    expect(html).not.toContain("<label");
    expect(html).toContain(`aria-labelledby="${labelledSpanId(html)}"`);
  });

  it("labels a raw host textarea child (oauth-shared's paste box)", () => {
    const html = renderToStaticMarkup(
      <Field label="Callback URL or authorization code">
        <textarea className="admin-input" value="" readOnly onChange={() => undefined} />
      </Field>,
    );
    expect(html).not.toContain("<label");
    expect(html).toContain(`aria-labelledby="${labelledSpanId(html)}"`);
  });

  it("never adopts a non-control child into a label — buttons keep their own names", () => {
    const html = renderToStaticMarkup(
      <Field label="Row">
        <div>
          <button type="button">All data</button>
        </div>
      </Field>,
    );
    expect(html).not.toContain("<label");
    expect(html).toContain(">All data</button>");
  });
});
