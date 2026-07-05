// React.lazy extracting a named export from a dynamic import.
const InviteTeam = () =>
  import('./Steps').then((m) => ({ default: m.InviteTeamStep }));

export function App() {
  return InviteTeam;
}
