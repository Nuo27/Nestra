import { createContext } from "react"

/// Label and description ids a `Field` publishes for the control rendered
/// inside it. `Input`, `Textarea` and `SelectTrigger` read this so the label,
/// hint and error reach assistive tech without each caller wiring the
/// `aria-*` attributes by hand. Callers that pass their own values win.
export const FieldContext = createContext<{
  labelId: string
  describedBy?: string
} | undefined>(undefined)
