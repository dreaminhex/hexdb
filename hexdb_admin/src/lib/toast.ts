import { toast as sonner } from "sonner"

type Message = Parameters<typeof sonner.error>[0]
type Options = Parameters<typeof sonner.error>[1]

// Errors stay until they're dismissed (the close button): an error that vanishes after a few
// seconds can't be read, and it's usually the one message that matters. Everything else is
// sonner's own toast.
export const toast = Object.assign((message: Message, options?: Options) => sonner(message, options), sonner, {
  error: (message: Message, options?: Options) => sonner.error(message, { duration: Infinity, ...options }),
})
