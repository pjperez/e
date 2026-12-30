import { invoke, type ModelChoice, type ProviderItem } from "./api";

export async function reviewChanges(sid: string, models: ModelChoice[], providers: ProviderItem[], open: (id: string) => Promise<void>): Promise<void> {
  const files = await invoke<string[]>("review_files", { sid });
  if (!files.length) throw new Error("No eligible tracked changes. Untracked and sensitive files are excluded.");
  const dialog = document.createElement("dialog");
  dialog.className = "modal review";
  dialog.setAttribute("aria-labelledby", "review-title");
  dialog.innerHTML = `
    <div class="settings-scroll">
      <h3 id="review-title">Review changes</h3>
      <div class="field">
        <label for="review-model">Reviewer</label>
        <select id="review-model"></select>
        <p id="review-target" class="note"></p>
      </div>
      <fieldset><legend>Tracked files · Choose up to 12</legend></fieldset>
      <p class="note">Check the preview for secrets. Only this text goes to the reviewer, in a separate read-only chat. Charges may apply.</p>
      <pre aria-label="Text to send for review" tabindex="0" hidden></pre>
    </div>
    <div class="settings-footer">
      <p class="ext-err" role="alert"></p>
      <div class="modal-actions"><button type="button">Cancel</button><button type="button" class="primary" disabled>Preview diff</button></div>
    </div>`;
  const select = dialog.querySelector("select")!;
  for (const model of models) {
    const engine = model.kind.startsWith("copilot") ? "Copilot" : "Native";
    select.add(new Option(`${engine} · ${model.provider_name} · ${model.model}`));
  }
  const choices = dialog.querySelector("fieldset")!;
  for (const file of files) {
    const label = document.createElement("label");
    const box = document.createElement("input");
    box.type = "checkbox";
    box.value = file;
    label.append(box, file);
    choices.append(label);
  }
  const preview = dialog.querySelector("pre")!;
  const error = dialog.querySelector<HTMLElement>("[role=alert]")!;
  const submit = dialog.querySelector<HTMLButtonElement>(".primary")!;
  const cancel = dialog.querySelector("button")!;
  let accepted = false;
  const paths = () => Array.from(choices.querySelectorAll<HTMLInputElement>("input:checked"), box => box.value);
  const reset = () => {
    const model = models[select.selectedIndex];
    const provider = providers.find(p => p.id === model?.provider_id);
    const target = provider?.base_url || (provider?.mode.account ? `GitHub @${provider.mode.account}` : "Copilot account");
    dialog.querySelector("#review-target")!.textContent = `Destination: ${target}`;
    preview.hidden = true;
    preview.textContent = "";
    error.textContent = "";
    submit.textContent = "Preview diff";
    const count = paths().length;
    if (count > 12) error.textContent = "Select no more than 12 files.";
    submit.disabled = !model || count === 0 || count > 12;
  };
  reset();
  choices.onchange = select.onchange = reset;
  cancel.onclick = () => dialog.close();
  dialog.onclose = () => dialog.remove();
  dialog.oncancel = ev => { if (cancel.disabled) ev.preventDefault(); };
  submit.onclick = async () => {
    choices.disabled = select.disabled = submit.disabled = cancel.disabled = true;
    try {
      const selected = paths();
      if (preview.hidden) {
        preview.textContent = await invoke<string>("review_preview", { sid, paths: selected });
        preview.hidden = false;
        submit.textContent = "Send for review…";
        preview.focus();
      } else {
        const model = models[select.selectedIndex];
        const result = await invoke<{ id: string }>("start_review", {
          sid, paths: selected, expected: preview.textContent, provider: model.provider_id, model: model.model,
        });
        accepted = true;
        await open(result.id);
        dialog.close();
      }
    } catch (e) {
      if (accepted) {
        cancel.textContent = "Close";
        error.textContent = `Review started. Open it from the chat list. ${e}`;
      } else {
        reset();
        error.textContent = String(e);
      }
    } finally {
      cancel.disabled = false;
      choices.disabled = select.disabled = accepted;
      submit.disabled = accepted || paths().length === 0 || paths().length > 12 || select.selectedIndex < 0;
    }
  };
  document.body.append(dialog);
  dialog.showModal();
}
