/** @type {import('tailwindcss').Config} */
export default {
  content: ["./index.html", "./src/**/*.{js,ts,jsx,tsx}"],
  theme: {
    extend: {
      colors: {
        // Brand palette
        campus: {
          50:  "#f0f9ff",
          100: "#e0f2fe",
          500: "#0ea5e9",
          600: "#0284c7",
          700: "#0369a1",
          900: "#0c4a6e",
        },
        // Semantic WCAG 2.2 AA foreground & status tokens (light surfaces)
        fg: {
          muted: "var(--fg-muted)",
          subtle: "var(--fg-subtle)",
          icon: "var(--fg-icon)",
        },
        status: {
          info: "var(--status-info)",
          success: "var(--status-success)",
          warning: "var(--status-warning)",
        },
      },
    },
  },
  plugins: [],
};

