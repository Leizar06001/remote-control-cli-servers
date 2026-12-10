#!/bin/sh
# Claude Manager : dit à l'app ce que fait chaque session (hook de Claude Code).
# Crée ~/.claude-manager/state/<session>.<état>.<heure>/ : un dossier vide, que
# l'app lit par la liste de dossiers du serveur. N'affiche rien, n'échoue jamais.
state="$1"
dir="$HOME/.claude-manager/state"
input=$(cat)
id=$(printf '%s' "$input" | sed -n 's/.*"session_id"[[:space:]]*:[[:space:]]*"\([0-9A-Za-z_-]*\)".*/\1/p' | head -n 1)
[ -n "$id" ] || exit 0
if [ "$state" = notify ]; then
  case "$input" in
    *ermission* | *elicitation* | *"needs your"*) state=question ;;
    *"waiting for your input"* | *idle_prompt*)
      # Claude attend aussi quand il pose une question : elle reste.
      for old in "$dir/$id".question.*; do [ -d "$old" ] && exit 0; done
      state=idle ;;
    *) exit 0 ;;
  esac
fi
mkdir -p "$dir" 2>/dev/null || exit 0
for old in "$dir/$id".*; do
  [ -d "$old" ] && rmdir "$old" 2>/dev/null
done
[ "$state" = ended ] || mkdir "$dir/$id.$state.$(date +%s)" 2>/dev/null
# Le ménage : les sessions sans nouvelles depuis 2 jours.
find "$dir" -mindepth 1 -maxdepth 1 -type d -mmin +2880 -exec rmdir {} + 2>/dev/null
exit 0
