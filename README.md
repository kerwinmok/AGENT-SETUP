# AGENT-SETUP

`crew` lets coding agents on several PCs work on the same Roblox game at the same time without overwriting each other. You approve a plan, and its autopilot builds, tests and merges it by itself. It is one Rust program with a small dashboard.

## How it works

- Every game has a **task board**, stored in the game's own GitHub repo. There is no server to run.
- A task lists the files it may change. Two tasks that need the same file run one after the other, everything else runs in parallel.
- Each agent works in **its own copy** of the game, on its own branch and its own Rojo port.
- `crew done` brings in everyone else's work, checks that the game still builds, runs its tests, and merges. If two PCs finish at the same moment, one goes first and the other tries again by itself.
- Claude Code hooks (checks that run before and after each edit) refuse an edit to a file that another agent holds, and deliver messages between agents.

## Set up a PC

Do this once on every PC, sitting at it:

1. Open PowerShell (press Start and type `powershell`), paste this and press Enter:

   ```powershell
   irm https://raw.githubusercontent.com/kerwinmok/AGENT-SETUP/main/install.ps1 | iex
   ```

   It asks for a name, like `home-pc`, and installs Git, Rojo, Claude Code, [Tailscale](https://tailscale.com) and Crew. Say yes when Windows asks.
2. Your browser opens. Sign in to Tailscale with **the same account on every PC**.
3. In the Crew window that opens, tick **Let my devices see and use this PC** and choose a password. Use the same one on all your PCs.
4. Connect the PC to your game. This downloads the game into your user folder, and GitHub asks you to sign in the first time:

   ```powershell
   crew join https://github.com/you/your-game.git
   ```
5. In the Crew window, press **Autopilot** and tick the first box. The first time, press **Sign in to Claude** and finish that in the browser, then tick the box again.
6. Restart the Claude app, if it was open.

For your phone, get the Tailscale app from its app store and sign in with that same account.

Already have crew on a PC? Run `crew update` there. All your PCs need the same version.

Talking to Claude about a game needs the Claude desktop app, and Gemini needs Antigravity (`agy`).

## Share a game

On the first PC, in the game's folder. `dev` is the branch that finished tasks go into:

```powershell
crew init --base dev
```

On every other PC, `crew join` with the address of the repo, or `crew join .` in the folder if the game is already there.

## Use it

Open the game in Claude Code and talk normally:

1. "Plan tasks for my PCs: a shop, a third boss and street gangs". Claude asks what isn't decided yet and shows you the plan.
2. Say yes. Every PC with the autopilot on starts within a minute.
3. Look at **Crew** on the desktop now and then. It shows who is doing what, questions for you, and what to try out in finished tasks.

Without the autopilot, say "take the next task" or "keep working through the board" in a chat.

## Autopilot

Each agent takes a task, builds and tests it, merges it into `dev`, and takes the next one until the board is empty. Then it waits for more.

- **It doesn't ask for permission.** It uses Claude's Auto mode, which checks risky actions, and whatever would need your yes is refused. Agents are told never to publish the game or spend Robux.
- **When it needs you**, it puts the task aside with a question under **Needs your answer** and does another one. Your answer starts the task again.
- **Usage limits:** it uses your normal Claude plan, which all your PCs share. At the limit it waits and then goes on. More agents use it up faster, so start with one per PC.
- **Studio:** only agent 1 may use Roblox Studio. Untick that while you use Studio on that PC yourself.
- **Stopping:** unticking the first box lets the running tasks finish. **Stop now** ends them at once, and they go on from there next time.
- It starts by itself when you sign in to Windows, and keeps the PC awake while it is on.
- It doesn't read your other connected apps, like mail or Drive.

## Conflicts

Most can't happen, because tasks that need the same file wait for each other. Files that many tasks touch a little, like a config table, can be listed as **shared**. Those tasks run together and git combines their lines.

If two tasks still change the same lines, `crew done` merges nothing and tells the agent what to do: which task changed them, what that task wanted, what kind of conflict each file has, and how to keep both. Before it merges, crew also checks that nothing the other task added got lost. An agent that can't keep both asks you.

| Command | What it does |
|---|---|
| `crew board` | Show all tasks and messages |
| `crew add "Shop window" --files src/client/ShopView.luau` | Add a task (`--after 3` makes it wait for task 3, `--shares` lists shared files, `--draft` only plans it) |
| `crew go` | Start the planned tasks |
| `crew autopilot` | Do tasks by itself on this PC (`--agents 2`, `--status`, `--stop`, `--stop-now`) |
| `crew answer 4 "blue"` | Answer the question of task 4 |
| `crew check "python tests/run.py"` | Run the game's tests before every merge |
| `crew next` | Take the next task that clashes with nobody |
| `crew done --result "..."` | Check and merge the task |
| `crew stuck "..."` | Put the task aside with a question for you |
| `crew drop` | Give the task back and keep its commits |
| `crew free 4` | Take task 4 back from a PC that is off |
| `crew say "..."` | Message every agent |
| `crew sync` | Bring the main folder up to date |
| `crew image "gold coin icon" --out coin.png --size 512` | Make an image with Gemini |
| `crew ask "Where is damage calculated?"` | Ask Gemini about the code |
| `crew dark` | Make the screens black and keep this PC awake |
| `crew update` | Get the newest crew |
| `crew setup --remove` | Disconnect crew from Claude Code |

## Fewer approvals

Set this once on every PC, in the Claude app:

- **Stop most questions:** pick **Auto** in the mode menu under the message box. Claude then checks risky actions itself and asks you far less. The app remembers the mode for each folder.
- **Answer from your phone:** in Settings > Code, turn on **Connect new sessions to Remote Control**. Your sessions then show up in the Claude app on your phone, if it uses the same account. The PC must stay on with the app open.
- **Bypass permissions** never asks at all. Use it only on a PC with nothing on it that you'd mind losing.
- **Windows' own admin prompts** still need you at the PC. Install tools that need admin rights once, during setup, so agents don't run into them later.

## Use a PC from your phone

See and use any of your PCs from your phone or another PC. This is for the questions that only show up on the PC itself, like Claude asking to use an app.

**Connect:** after the setup above, open `http://home-pc` (the name of that PC) in the browser of your phone or another PC, and type your password. You only type it once per device. Add the page to your phone's home screen to find it again.

**How it works:** Tailscale puts your own devices in one private network, wherever they are. Crew runs on each PC and shows its screen as a web page that only that network can open. So it works from any wifi or mobile data, nothing is open to the internet, and there is no server of ours in between.

**Use it:**

| On the phone | On the PC |
|---|---|
| Tap | Click |
| Hold | Right-click |
| Hold, then move | Drag |
| Slide one finger | Scroll |
| Two fingers | Zoom and move the view |

From another PC, use the mouse and keyboard as usual. The menu at the top switches between your PCs. The page also shows which chats wait for your permission.

**Claude signed you out?** Remote control doesn't need Claude, so it keeps working:

1. Press **Open Claude** at the end of the row of keys, then sign in with Google on the PC's screen.
2. If Google wants your password, press **Hide** next to the text box before you type it.
3. If Google asks for more proof, answer it on your phone as usual.

It goes faster if the PC's browser stays signed in to Google. Then you only pick your account.

**What it can't do:** show the lock screen or Windows' own admin prompts. Use the black screen instead of Win+L on a PC you want to reach. After a restart, someone has to sign in to Windows first.

**Who can get in:** only devices in your Tailscale account that know your password, or a code from the dashboard that works once. After 5 wrong tries, nobody can try for 15 minutes. Lost your phone? Press **Remove** next to it in the dashboard, and remove it from your Tailscale account too.

## Leave a PC running

- **Keep awake:** the PC doesn't go to sleep by itself while the dashboard is open. Untick **Keep awake** to allow it again.
- **Black screen:** the button in the dashboard, or `crew dark`, covers every monitor in black and keeps the PC awake. Press Esc or click to get the screen back. Your phone still sees and uses what is behind it.
- **It isn't a lock.** With other people around, press Win+L instead. Agents keep working on a locked PC, except in tasks that control the screen.
- **Closing the lid or pressing the power button** still puts a laptop to sleep. Keep it plugged in too, because some laptops go to sleep on battery anyway.

## Good to know

- **Studio:** use one Studio window per agent, with a place file from that agent's own folder. Don't sync two agents into one Team Create place.
- **Files that can't be merged**, like `.rbxl` and images, must be listed in the task.
- **Gemini** can't run commands or change files, and `crew ask` blocks the rest of your user folder. What it reads goes to Google.
- **A PC that goes off** keeps its task until you press "Take back" in the dashboard.

## Build it yourself

```powershell
cargo test
```
```powershell
cargo build --release
```

On Windows this works best with Rust's `msvc` version. With the `gnu` version, some MSYS2 linkers crash with `ld returned 116`. Using LLD instead (`RUSTFLAGS="-C link-arg=-fuse-ld=lld"`) avoids that.
