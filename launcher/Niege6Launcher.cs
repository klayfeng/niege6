// Niege6 GUI 启动器：面向 Foxhound RTX 重构版的中文图形化配置与启动工具。
// 使用 Windows 自带 .NET Framework 4.x csc.exe 编译（C# 5，零第三方依赖）。
// 所有配置自动保存到 %LOCALAPPDATA%\victory\niege6-launcher.ini，
// 点击“开始游戏”后按所选参数调用 scripts\play-rtx4060ti-12600kf.ps1。

using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Drawing;
using System.Drawing.Imaging;
using System.Globalization;
using System.IO;
using System.Reflection;
using System.Runtime.InteropServices;
using System.Text;
using System.Text.RegularExpressions;
using System.Windows.Forms;
using Microsoft.Win32;

[assembly: AssemblyTitle("Niege6 游戏启动器")]
[assembly: AssemblyProduct("Niege6 Launcher")]
[assembly: AssemblyDescription("Foxhound RTX (niege6) 图形化画质与参数启动器")]
[assembly: AssemblyCopyright("GPL-3.0-or-later")]
[assembly: AssemblyVersion("1.0.0.0")]
[assembly: AssemblyFileVersion("1.0.0.0")]

namespace Niege6Launcher
{
    static class Native
    {
        [DllImport("user32.dll")]
        public static extern bool SetProcessDPIAware();

        [DllImport("user32.dll", SetLastError = true)]
        public static extern bool SetProcessDpiAwarenessContext(IntPtr dpiContext);

        [DllImport("dwmapi.dll")]
        public static extern int DwmSetWindowAttribute(IntPtr hwnd, int attr, ref int attrValue, int attrSize);

        [DllImport("user32.dll")]
        public static extern bool PrintWindow(IntPtr hwnd, IntPtr hdcBlt, uint nFlags);

        public static void EnableDpiAwareness()
        {
            try
            {
                // DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 = -4
                SetProcessDpiAwarenessContext(new IntPtr(-4));
            }
            catch
            {
                try { SetProcessDPIAware(); } catch { }
            }
        }

        public static void EnableDarkTitleBar(IntPtr handle)
        {
            try
            {
                int useDark = 1;
                if (DwmSetWindowAttribute(handle, 20, ref useDark, sizeof(int)) != 0)
                {
                    DwmSetWindowAttribute(handle, 19, ref useDark, sizeof(int));
                }
            }
            catch { }
        }

        public static float GetDpiScale()
        {
            try
            {
                using (Graphics g = Graphics.FromHwnd(IntPtr.Zero))
                {
                    return g.DpiX / 96.0f;
                }
            }
            catch
            {
                return 1.0f;
            }
        }
    }

    static class Theme
    {
        public static readonly Color BgWindow = Color.FromArgb(16, 19, 26);
        public static readonly Color BgSidebar = Color.FromArgb(21, 25, 34);
        public static readonly Color BgCard = Color.FromArgb(27, 32, 44);
        public static readonly Color BgInput = Color.FromArgb(19, 23, 33);
        public static readonly Color BgHover = Color.FromArgb(37, 45, 62);
        public static readonly Color Border = Color.FromArgb(46, 56, 76);
        public static readonly Color BorderActive = Color.FromArgb(59, 130, 246);

        public static readonly Color Accent = Color.FromArgb(37, 99, 235);
        public static readonly Color AccentSoft = Color.FromArgb(30, 48, 84);
        public static readonly Color PlayGreen = Color.FromArgb(16, 185, 129);
        public static readonly Color PlayGreenHover = Color.FromArgb(5, 150, 105);

        public static readonly Color TextPrimary = Color.FromArgb(241, 245, 249);
        public static readonly Color TextSecondary = Color.FromArgb(162, 174, 196);
        public static readonly Color TextMuted = Color.FromArgb(116, 130, 154);
        public static readonly Color StatusOk = Color.FromArgb(52, 211, 153);
        public static readonly Color StatusWarn = Color.FromArgb(251, 191, 36);

        public static readonly Font FontTitle = new Font("Microsoft YaHei UI", 13.5f, FontStyle.Bold);
        public static readonly Font FontSection = new Font("Microsoft YaHei UI", 10.0f, FontStyle.Bold);
        public static readonly Font FontBody = new Font("Microsoft YaHei UI", 9.0f, FontStyle.Regular);
        public static readonly Font FontBodyBold = new Font("Microsoft YaHei UI", 9.0f, FontStyle.Bold);
        public static readonly Font FontSmall = new Font("Microsoft YaHei UI", 8.25f, FontStyle.Regular);
        public static readonly Font FontMono = new Font("Consolas", 8.75f, FontStyle.Regular);
    }

    class OptionItem
    {
        public string Value;
        public string Label;

        public OptionItem(string value, string label)
        {
            Value = value;
            Label = label;
        }

        public override string ToString()
        {
            return Label;
        }
    }

    class DarkComboBox : ComboBox
    {
        public DarkComboBox(float dpiScale)
        {
            DropDownStyle = ComboBoxStyle.DropDownList;
            DrawMode = DrawMode.OwnerDrawFixed;
            FlatStyle = FlatStyle.Flat;
            BackColor = Theme.BgInput;
            ForeColor = Theme.TextPrimary;
            Font = Theme.FontBody;
            ItemHeight = (int)Math.Round(24 * dpiScale);
        }

        protected override void OnDrawItem(DrawItemEventArgs e)
        {
            if (e.Index < 0 || e.Index >= Items.Count)
            {
                e.DrawBackground();
                return;
            }
            bool selected = (e.State & DrawItemState.Selected) == DrawItemState.Selected;
            Color bg = !Enabled ? Color.FromArgb(24, 28, 38) : (selected ? Theme.Accent : Theme.BgInput);
            Color fg = !Enabled ? Theme.TextMuted : (selected ? Color.White : Theme.TextPrimary);

            using (SolidBrush brush = new SolidBrush(bg))
            {
                e.Graphics.FillRectangle(brush, e.Bounds);
            }
            string text = GetItemText(Items[e.Index]);
            Rectangle textRect = new Rectangle(e.Bounds.X + 6, e.Bounds.Y, e.Bounds.Width - 12, e.Bounds.Height);
            TextRenderer.DrawText(e.Graphics, text, Font, textRect, fg,
                TextFormatFlags.Left | TextFormatFlags.VerticalCenter | TextFormatFlags.EndEllipsis);
        }
    }

    class CardPanel : Panel
    {
        public Color BorderColor = Theme.Border;

        public CardPanel()
        {
            BackColor = Theme.BgCard;
            DoubleBuffered = true;
        }

        protected override void OnPaint(PaintEventArgs e)
        {
            base.OnPaint(e);
            using (Pen p = new Pen(BorderColor, 1))
            {
                e.Graphics.DrawRectangle(p, 0, 0, Width - 1, Height - 1);
            }
        }
    }

    class ConfigStore
    {
        public static readonly string Dir = Path.Combine(
            Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
            "victory");
        public static readonly string IniPath = Path.Combine(Dir, "niege6-launcher.ini");

        private readonly Dictionary<string, string> _data = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);

        public static ConfigStore Load()
        {
            ConfigStore store = new ConfigStore();
            try
            {
                if (File.Exists(IniPath))
                {
                    foreach (string line in File.ReadAllLines(IniPath, Encoding.UTF8))
                    {
                        int eq = line.IndexOf('=');
                        if (eq > 0)
                        {
                            string k = line.Substring(0, eq).Trim();
                            string v = Unescape(line.Substring(eq + 1));
                            store._data[k] = v;
                        }
                    }
                }
            }
            catch { }
            return store;
        }

        public string Get(string key, string fallback)
        {
            string val;
            return _data.TryGetValue(key, out val) ? val : fallback;
        }

        public bool GetBool(string key, bool fallback)
        {
            string val;
            if (!_data.TryGetValue(key, out val)) return fallback;
            return string.Equals(val, "1", StringComparison.OrdinalIgnoreCase)
                || string.Equals(val, "true", StringComparison.OrdinalIgnoreCase);
        }

        public int GetInt(string key, int fallback)
        {
            string val;
            int n;
            if (_data.TryGetValue(key, out val) && int.TryParse(val, NumberStyles.Integer, CultureInfo.InvariantCulture, out n))
            {
                return n;
            }
            return fallback;
        }

        public void Set(string key, string value)
        {
            _data[key] = value ?? "";
        }

        public void SetBool(string key, bool value)
        {
            _data[key] = value ? "1" : "0";
        }

        public void Save()
        {
            try
            {
                Directory.CreateDirectory(Dir);
                List<string> lines = new List<string>();
                foreach (KeyValuePair<string, string> kv in _data)
                {
                    string escaped = (kv.Value ?? "").Replace("\r", "").Replace("\\", "\\\\").Replace("\n", "\\n");
                    lines.Add(kv.Key + "=" + escaped);
                }
                lines.Sort(StringComparer.Ordinal);
                File.WriteAllLines(IniPath, lines.ToArray(), new UTF8Encoding(false));
            }
            catch { }
        }

        private static string Unescape(string s)
        {
            StringBuilder sb = new StringBuilder(s.Length);
            for (int i = 0; i < s.Length; i++)
            {
                if (s[i] == '\\' && i + 1 < s.Length)
                {
                    i++;
                    sb.Append(s[i] == 'n' ? '\n' : s[i]);
                }
                else
                {
                    sb.Append(s[i]);
                }
            }
            return sb.ToString();
        }
    }

    static class HardwareProbe
    {
        public static string DetectGpuSummary(out int vramGb)
        {
            vramGb = 0;
            string bestName = "";
            try
            {
                using (RegistryKey cls = Registry.LocalMachine.OpenSubKey(@"SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}"))
                {
                    if (cls != null)
                    {
                        foreach (string subName in cls.GetSubKeyNames())
                        {
                            try
                            {
                                using (RegistryKey sub = cls.OpenSubKey(subName))
                                {
                                    if (sub == null) continue;
                                    string desc = sub.GetValue("DriverDesc") as string;
                                    object memObj = sub.GetValue("HardwareInformation.qwMemorySize");
                                    if (string.IsNullOrEmpty(desc) || memObj == null) continue;
                                    long bytes = 0;
                                    if (memObj is long) bytes = (long)memObj;
                                    else if (memObj is int) bytes = (uint)(int)memObj;
                                    else if (memObj is byte[])
                                    {
                                        byte[] b = (byte[])memObj;
                                        if (b.Length >= 8) bytes = BitConverter.ToInt64(b, 0);
                                        else if (b.Length >= 4) bytes = BitConverter.ToUInt32(b, 0);
                                    }
                                    int gb = (int)Math.Round(bytes / (1024.0 * 1024.0 * 1024.0));
                                    bool isNv = desc.IndexOf("NVIDIA", StringComparison.OrdinalIgnoreCase) >= 0
                                        || desc.IndexOf("GeForce", StringComparison.OrdinalIgnoreCase) >= 0
                                        || desc.IndexOf("RTX", StringComparison.OrdinalIgnoreCase) >= 0;
                                    if (gb > vramGb || (isNv && bestName.IndexOf("NVIDIA", StringComparison.OrdinalIgnoreCase) < 0 && gb > 0))
                                    {
                                        vramGb = gb;
                                        bestName = desc;
                                    }
                                }
                            }
                            catch { }
                        }
                    }
                }
            }
            catch { }

            if (!string.IsNullOrEmpty(bestName) && vramGb > 0)
            {
                return string.Format("{0} ({1} GB)", bestName, vramGb);
            }
            return "未检测到独立显卡显存";
        }

        public static string FindRepoRoot()
        {
            string dir = AppDomain.CurrentDomain.BaseDirectory;
            for (int i = 0; i < 6 && !string.IsNullOrEmpty(dir); i++)
            {
                string script = Path.Combine(dir, @"scripts\play-rtx4060ti-12600kf.ps1");
                if (File.Exists(script)) return dir;
                DirectoryInfo parent = Directory.GetParent(dir.TrimEnd('\\', '/'));
                dir = parent != null ? parent.FullName : null;
            }
            string cwd = Environment.CurrentDirectory;
            if (File.Exists(Path.Combine(cwd, @"scripts\play-rtx4060ti-12600kf.ps1"))) return cwd;
            return AppDomain.CurrentDomain.BaseDirectory;
        }

        public static string ReadGameDirFromToml(string repoRoot)
        {
            try
            {
                string toml = Path.Combine(repoRoot, "victory.toml");
                if (!File.Exists(toml)) return "";
                string text = File.ReadAllText(toml, Encoding.UTF8);
                Match m = Regex.Match(text, @"^\s*game_dir\s*=\s*['""]([^'""]+)['""]", RegexOptions.Multiline);
                if (m.Success) return m.Groups[1].Value;
            }
            catch { }
            return "";
        }
    }

    class MainForm : Form
    {
        private readonly float _dpi;
        private readonly string _repoRoot;
        private readonly string _launcherScript;
        private readonly int _detectedVramGb;
        private readonly string _gpuSummary;
        private readonly ConfigStore _store;
        private readonly bool _readOnlyStore;
        private bool _updatingUi;
        private string _activePreset = "balanced";

        // Navigation
        private readonly List<Button> _navButtons = new List<Button>();
        private readonly List<Panel> _pages = new List<Panel>();

        // Top presets
        private readonly Dictionary<string, Button> _presetButtons = new Dictionary<string, Button>();

        // Paths & Status
        private TextBox _txtGameDir;
        private TextBox _txtStreamlineDir;
        private Label _lblStatusGpu;
        private Label _lblStatusExe;
        private Label _lblStatusDlss;

        // Page 0: Graphics & Upscaling
        private DarkComboBox _cmbConsole;
        private DarkComboBox _cmbRes;
        private DarkComboBox _cmbDlss;
        private DarkComboBox _cmbDlssPreset;
        private CheckBox _chkFrameGen;
        private DarkComboBox _cmbFps;
        private CheckBox _chkCustomGfx;
        private TrackBar _trkLod;
        private Label _lblLodVal;
        private TrackBar _trkGrass;
        private Label _lblGrassVal;
        private DarkComboBox _cmbAniso;
        private CheckBox _chkDisableMotionBlur;
        private CheckBox _chkDisableRtShadows;

        // Page 1: Performance & GPU
        private CheckBox _chkZeroShadow;
        private CheckBox _chkUploadQueue;
        private CheckBox _chkNarrowBarriers;
        private DarkComboBox _cmbConstMode;
        private DarkComboBox _cmbAdaptiveMips;
        private DarkComboBox _cmbPipelineWait;
        private DarkComboBox _cmbBuild;
        private CheckBox _chkNoPrepare;
        private CheckBox _chkSkipPreflight;

        // Page 2: Visual Fixes & Lighting
        private CheckBox _chkFixWaterBlocks;
        private TrackBar _trkAmbient;
        private Label _lblAmbientVal;
        private TrackBar _trkAmbientAir;
        private Label _lblAmbientAirVal;
        private CheckBox _chkAmbientSpecular;
        private CheckBox _chkBvhMiss;
        private CheckBox _chkNanScrub;

        // Page 3: Overlay & Advanced
        private CheckBox _chkMonitor;
        private TextBox _txtExtraEnv;

        // Bottom bar
        private TextBox _txtCmdPreview;
        private Button _btnPrepare;
        private Button _btnPlay;
        private Label _lblFooterHint;

        public MainForm(bool readOnlyStore)
        {
            _readOnlyStore = readOnlyStore;
            _dpi = Native.GetDpiScale();
            _repoRoot = HardwareProbe.FindRepoRoot();
            _launcherScript = Path.Combine(_repoRoot, @"scripts\play-rtx4060ti-12600kf.ps1");
            _gpuSummary = HardwareProbe.DetectGpuSummary(out _detectedVramGb);
            _store = readOnlyStore ? new ConfigStore() : ConfigStore.Load();

            Text = "Niege6 游戏启动器  |  Foxhound RTX 图形配置中心";
            StartPosition = FormStartPosition.CenterScreen;
            BackColor = Theme.BgWindow;
            ForeColor = Theme.TextPrimary;
            Font = Theme.FontBody;
            AutoScaleMode = AutoScaleMode.None;
            DoubleBuffered = true;

            // Compute DPI-scaled window size clamped nicely inside the primary working area.
            Rectangle wa = Screen.PrimaryScreen.WorkingArea;
            int targetW = Math.Min(S(1080), (int)(wa.Width * 0.95));
            int targetH = Math.Min(S(740), (int)(wa.Height * 0.95));
            MinimumSize = new Size(Math.Min(S(940), targetW), Math.Min(S(640), targetH));
            ClientSize = new Size(targetW, targetH);

            BuildUi();
            LoadFromStore();
            RefreshControlStates();
            UpdateCommandPreview();
            RefreshEnvironmentStatus();
        }

        private int S(int px)
        {
            return (int)Math.Round(px * _dpi);
        }

        protected override void OnHandleCreated(EventArgs e)
        {
            base.OnHandleCreated(e);
            Native.EnableDarkTitleBar(Handle);
        }

        private void BuildUi()
        {
            Panel header = BuildHeaderPanel();
            header.Dock = DockStyle.Top;

            Panel footer = BuildFooterPanel();
            footer.Dock = DockStyle.Bottom;

            Panel body = new Panel();
            body.Dock = DockStyle.Fill;
            body.BackColor = Theme.BgWindow;

            Panel sidebar = BuildSidebarPanel();
            sidebar.Dock = DockStyle.Left;

            Panel contentHost = new Panel();
            contentHost.Dock = DockStyle.Fill;
            contentHost.BackColor = Theme.BgWindow;
            contentHost.Padding = new Padding(S(16), S(12), S(16), S(12));

            Panel pageGraphics = BuildGraphicsPage();
            Panel pagePerf = BuildPerformancePage();
            Panel pageVisual = BuildVisualPage();
            Panel pageAdvanced = BuildAdvancedPage();

            _pages.Add(pageGraphics);
            _pages.Add(pagePerf);
            _pages.Add(pageVisual);
            _pages.Add(pageAdvanced);

            foreach (Panel p in _pages)
            {
                p.Dock = DockStyle.Fill;
                p.Visible = false;
                p.AutoScroll = true;
                contentHost.Controls.Add(p);
            }

            body.Controls.Add(contentHost);
            body.Controls.Add(sidebar);

            Controls.Add(body);
            Controls.Add(footer);
            Controls.Add(header);

            SwitchPage(0);
        }

        private Panel BuildHeaderPanel()
        {
            Panel header = new Panel();
            header.Height = S(106);
            header.BackColor = Theme.BgSidebar;
            header.Padding = new Padding(S(16), S(8), S(16), S(6));
            header.Paint += delegate(object s, PaintEventArgs e)
            {
                using (Pen pen = new Pen(Theme.Border, 1))
                {
                    e.Graphics.DrawLine(pen, 0, header.Height - 1, header.Width, header.Height - 1);
                }
            };

            TableLayoutPanel rows = new TableLayoutPanel();
            rows.Dock = DockStyle.Fill;
            rows.ColumnCount = 1;
            rows.RowCount = 3;
            rows.RowStyles.Add(new RowStyle(SizeType.Absolute, S(30)));
            rows.RowStyles.Add(new RowStyle(SizeType.Absolute, S(36)));
            rows.RowStyles.Add(new RowStyle(SizeType.Percent, 100));
            rows.BackColor = Color.Transparent;
            header.Controls.Add(rows);

            // Row 0: Brand left + GPU badge right
            Panel rowTitle = new Panel();
            rowTitle.Dock = DockStyle.Fill;
            rowTitle.BackColor = Color.Transparent;

            FlowLayoutPanel brandFlow = new FlowLayoutPanel();
            brandFlow.Dock = DockStyle.Left;
            brandFlow.AutoSize = true;
            brandFlow.WrapContents = false;
            brandFlow.BackColor = Color.Transparent;

            Label lblTitle = new Label();
            lblTitle.Text = "NIEGE6 LAUNCHER";
            lblTitle.Font = Theme.FontTitle;
            lblTitle.ForeColor = Theme.TextPrimary;
            lblTitle.AutoSize = true;
            lblTitle.Margin = new Padding(0, S(1), S(12), 0);
            brandFlow.Controls.Add(lblTitle);

            Label lblSub = new Label();
            lblSub.Text = "Foxhound RTX 重构版图形启动器";
            lblSub.Font = Theme.FontSmall;
            lblSub.ForeColor = Theme.TextSecondary;
            lblSub.AutoSize = true;
            lblSub.Margin = new Padding(0, S(8), 0, 0);
            brandFlow.Controls.Add(lblSub);

            _lblStatusGpu = new Label();
            _lblStatusGpu.Text = "显卡：" + _gpuSummary;
            _lblStatusGpu.Font = Theme.FontSmall;
            _lblStatusGpu.ForeColor = Theme.StatusOk;
            _lblStatusGpu.Dock = DockStyle.Right;
            _lblStatusGpu.AutoSize = true;
            _lblStatusGpu.TextAlign = ContentAlignment.MiddleRight;
            _lblStatusGpu.Padding = new Padding(0, S(6), 0, 0);

            rowTitle.Controls.Add(brandFlow);
            rowTitle.Controls.Add(_lblStatusGpu);
            rows.Controls.Add(rowTitle, 0, 0);

            // Row 1: Preset label + 4 evenly distributed preset buttons
            TableLayoutPanel presetRow = new TableLayoutPanel();
            presetRow.Dock = DockStyle.Fill;
            presetRow.ColumnCount = 5;
            presetRow.RowCount = 1;
            presetRow.ColumnStyles.Add(new ColumnStyle(SizeType.Absolute, S(116)));
            presetRow.ColumnStyles.Add(new ColumnStyle(SizeType.Percent, 25));
            presetRow.ColumnStyles.Add(new ColumnStyle(SizeType.Percent, 25));
            presetRow.ColumnStyles.Add(new ColumnStyle(SizeType.Percent, 25));
            presetRow.ColumnStyles.Add(new ColumnStyle(SizeType.Percent, 25));
            presetRow.BackColor = Color.Transparent;

            Label lblPresetTitle = new Label();
            lblPresetTitle.Text = "一键画质预设：";
            lblPresetTitle.Font = Theme.FontBodyBold;
            lblPresetTitle.ForeColor = Theme.TextSecondary;
            lblPresetTitle.Dock = DockStyle.Fill;
            lblPresetTitle.TextAlign = ContentAlignment.MiddleLeft;
            presetRow.Controls.Add(lblPresetTitle, 0, 0);

            AddPresetButton(presetRow, 1, "quality", "画质优先 (Quality)");
            AddPresetButton(presetRow, 2, "balanced", "均衡推荐 (Balanced)");
            AddPresetButton(presetRow, 3, "performance", "帧率优先 (Perf)");
            AddPresetButton(presetRow, 4, "seriess", "Series S 极速");
            rows.Controls.Add(presetRow, 0, 1);

            // Row 2: Environment status bar (2 columns)
            TableLayoutPanel statusRow = new TableLayoutPanel();
            statusRow.Dock = DockStyle.Fill;
            statusRow.ColumnCount = 2;
            statusRow.RowCount = 1;
            statusRow.ColumnStyles.Add(new ColumnStyle(SizeType.Percent, 46));
            statusRow.ColumnStyles.Add(new ColumnStyle(SizeType.Percent, 54));
            statusRow.BackColor = Color.Transparent;

            _lblStatusExe = new Label();
            _lblStatusExe.Font = Theme.FontSmall;
            _lblStatusExe.Dock = DockStyle.Fill;
            _lblStatusExe.TextAlign = ContentAlignment.MiddleLeft;
            _lblStatusExe.AutoEllipsis = true;
            statusRow.Controls.Add(_lblStatusExe, 0, 0);

            _lblStatusDlss = new Label();
            _lblStatusDlss.Font = Theme.FontSmall;
            _lblStatusDlss.Dock = DockStyle.Fill;
            _lblStatusDlss.TextAlign = ContentAlignment.MiddleLeft;
            _lblStatusDlss.AutoEllipsis = true;
            statusRow.Controls.Add(_lblStatusDlss, 1, 0);

            rows.Controls.Add(statusRow, 0, 2);

            return header;
        }

        private void AddPresetButton(TableLayoutPanel host, int col, string key, string caption)
        {
            Button btn = new Button();
            btn.Text = caption;
            btn.Tag = key;
            btn.Font = Theme.FontSmall;
            btn.Dock = DockStyle.Fill;
            btn.Margin = new Padding(0, S(3), col < 4 ? S(10) : 0, S(3));
            btn.FlatStyle = FlatStyle.Flat;
            btn.FlatAppearance.BorderSize = 1;
            btn.FlatAppearance.BorderColor = Theme.Border;
            btn.BackColor = Theme.BgCard;
            btn.ForeColor = Theme.TextPrimary;
            btn.Cursor = Cursors.Hand;
            btn.Click += delegate { ApplyPreset(key); };
            _presetButtons[key] = btn;
            host.Controls.Add(btn, col, 0);
        }

        private Panel BuildSidebarPanel()
        {
            Panel side = new Panel();
            side.Width = S(212);
            side.BackColor = Theme.BgSidebar;
            side.Padding = new Padding(S(12), S(14), S(12), S(14));
            side.Paint += delegate(object s, PaintEventArgs e)
            {
                using (Pen pen = new Pen(Theme.Border, 1))
                {
                    e.Graphics.DrawLine(pen, side.Width - 1, 0, side.Width - 1, side.Height);
                }
            };

            string[] titles = new string[]
            {
                "画面与画质设置",
                "性能与显存调优",
                "画面修复与光照",
                "监控与高级参数"
            };

            int y = S(14);
            for (int i = 0; i < titles.Length; i++)
            {
                int pageIndex = i;
                Button btn = new Button();
                btn.Text = "  " + titles[i];
                btn.TextAlign = ContentAlignment.MiddleLeft;
                btn.Font = Theme.FontBodyBold;
                btn.Location = new Point(S(12), y);
                btn.Size = new Size(S(186), S(42));
                btn.FlatStyle = FlatStyle.Flat;
                btn.FlatAppearance.BorderSize = 1;
                btn.FlatAppearance.BorderColor = Theme.BgSidebar;
                btn.BackColor = Theme.BgSidebar;
                btn.ForeColor = Theme.TextSecondary;
                btn.Cursor = Cursors.Hand;
                btn.Click += delegate { SwitchPage(pageIndex); };
                _navButtons.Add(btn);
                side.Controls.Add(btn);
                y += S(50);
            }

            // Quick utility links at sidebar bottom
            TableLayoutPanel utilBox = new TableLayoutPanel();
            utilBox.Dock = DockStyle.Bottom;
            utilBox.Height = S(168);
            utilBox.ColumnCount = 1;
            utilBox.RowCount = 5;
            utilBox.RowStyles.Add(new RowStyle(SizeType.Absolute, S(24)));
            utilBox.RowStyles.Add(new RowStyle(SizeType.Absolute, S(36)));
            utilBox.RowStyles.Add(new RowStyle(SizeType.Absolute, S(36)));
            utilBox.RowStyles.Add(new RowStyle(SizeType.Absolute, S(36)));
            utilBox.RowStyles.Add(new RowStyle(SizeType.Absolute, S(36)));
            utilBox.BackColor = Color.Transparent;

            Label lblUtil = new Label();
            lblUtil.Text = "常用快捷工具";
            lblUtil.Font = Theme.FontSmall;
            lblUtil.ForeColor = Theme.TextMuted;
            lblUtil.Dock = DockStyle.Fill;
            lblUtil.TextAlign = ContentAlignment.BottomLeft;
            utilBox.Controls.Add(lblUtil, 0, 0);

            Button btnLogs = CreateDockedGhostButton("打开游戏日志目录");
            btnLogs.Click += delegate { OpenFolder(Path.Combine(ConfigStore.Dir, "logs")); };
            utilBox.Controls.Add(btnLogs, 0, 1);

            Button btnTelemetry = CreateDockedGhostButton("打开监控报告目录");
            btnTelemetry.Click += delegate { OpenFolder(Path.Combine(ConfigStore.Dir, "telemetry")); };
            utilBox.Controls.Add(btnTelemetry, 0, 2);

            Button btnCheckDlss = CreateDockedGhostButton("测试 DLSS 设备支持");
            btnCheckDlss.Click += delegate { RunDlssCheck(); };
            utilBox.Controls.Add(btnCheckDlss, 0, 3);

            Button btnReset = CreateDockedGhostButton("恢复默认推荐配置");
            btnReset.Click += delegate { ResetToDefaults(); };
            utilBox.Controls.Add(btnReset, 0, 4);

            side.Controls.Add(utilBox);
            return side;
        }

        private Panel BuildGraphicsPage()
        {
            Panel page = new Panel();
            page.BackColor = Theme.BgWindow;

            TableLayoutPanel stack = CreatePageStack();
            page.Controls.Add(stack);

            // Card 1: Game Path
            CardPanel cardPath = CreateStackCard(stack, "游戏路径与 SDK 目录", S(100));
            TableLayoutPanel pathGrid = CreateCardGrid(cardPath, 3, 2, new float[] { 140, -1, 122 }, new int[] { 30, 30 });

            pathGrid.Controls.Add(CreateGridLabel("游戏目录 (必填)"), 0, 0);
            _txtGameDir = CreateDockedTextBox();
            _txtGameDir.TextChanged += OnSettingChanged;
            pathGrid.Controls.Add(_txtGameDir, 1, 0);
            Button btnBrowseGame = CreateDockedGhostButton("浏览文件夹...");
            btnBrowseGame.Click += delegate
            {
                using (FolderBrowserDialog dlg = new FolderBrowserDialog())
                {
                    dlg.Description = "选择包含游戏可执行文件 (.exe) 的目录";
                    if (Directory.Exists(_txtGameDir.Text)) dlg.SelectedPath = _txtGameDir.Text;
                    if (dlg.ShowDialog(this) == DialogResult.OK) _txtGameDir.Text = dlg.SelectedPath;
                }
            };
            pathGrid.Controls.Add(btnBrowseGame, 2, 0);

            pathGrid.Controls.Add(CreateGridLabel("Streamline SDK"), 0, 1);
            _txtStreamlineDir = CreateDockedTextBox();
            _txtStreamlineDir.TextChanged += OnSettingChanged;
            pathGrid.Controls.Add(_txtStreamlineDir, 1, 1);
            Button btnBrowseSl = CreateDockedGhostButton("浏览 bin\\x64...");
            btnBrowseSl.Click += delegate
            {
                using (FolderBrowserDialog dlg = new FolderBrowserDialog())
                {
                    dlg.Description = "选择包含 sl.interposer.dll 的 Streamline bin\\x64 目录";
                    if (Directory.Exists(_txtStreamlineDir.Text)) dlg.SelectedPath = _txtStreamlineDir.Text;
                    if (dlg.ShowDialog(this) == DialogResult.OK) _txtStreamlineDir.Text = dlg.SelectedPath;
                }
            };
            pathGrid.Controls.Add(btnBrowseSl, 2, 1);

            // Card 2: Resolution & Upscaling
            CardPanel cardRes = CreateStackCard(stack, "分辨率、主机档位与 DLSS 超分", S(142));
            TableLayoutPanel resGrid = CreateCardGrid(cardRes, 4, 3, new float[] { 126, -50, 118, -50 }, new int[] { 32, 32, 32 });

            resGrid.Controls.Add(CreateGridLabel("主机画质档位"), 0, 0);
            _cmbConsole = CreateDockedCombo(new OptionItem[]
            {
                new OptionItem("series-x", "Series X 高画质 (支持 DLSS)"),
                new OptionItem("series-s", "Series S 轻画质 (最低负载)")
            });
            _cmbConsole.SelectedIndexChanged += OnUserManualChanged;
            resGrid.Controls.Add(_cmbConsole, 1, 0);

            resGrid.Controls.Add(CreateGridLabel("输出分辨率"), 2, 0);
            _cmbRes = CreateDockedCombo(new OptionItem[]
            {
                new OptionItem("1440", "2560 x 1440 (1440p 原生补丁)"),
                new OptionItem("1080to1440", "1080p 渲染升至 1440p"),
                new OptionItem("4k", "3840 x 2160 (4K 原生)")
            });
            _cmbRes.SelectedIndexChanged += OnUserManualChanged;
            resGrid.Controls.Add(_cmbRes, 3, 0);

            resGrid.Controls.Add(CreateGridLabel("DLSS 超分辨率"), 0, 1);
            _cmbDlss = CreateDockedCombo(new OptionItem[]
            {
                new OptionItem("off", "关闭 (游戏自带缩放)"),
                new OptionItem("dlaa", "DLAA (原生抗锯齿)"),
                new OptionItem("quality", "Quality 质量档 (约 67%)"),
                new OptionItem("balanced", "Balanced 均衡档 (约 58%)"),
                new OptionItem("performance", "Performance 性能档 (50%)")
            });
            _cmbDlss.SelectedIndexChanged += OnUserManualChanged;
            resGrid.Controls.Add(_cmbDlss, 1, 1);

            resGrid.Controls.Add(CreateGridLabel("DLSS 模型预设"), 2, 1);
            _cmbDlssPreset = CreateDockedCombo(new OptionItem[]
            {
                new OptionItem("k", "Preset K (DLSS 4 Transformer)"),
                new OptionItem("j", "Preset J (Transformer 备选)"),
                new OptionItem("e", "Preset E (CNN 经典)"),
                new OptionItem("", "跟随驱动默认")
            });
            _cmbDlssPreset.SelectedIndexChanged += OnUserManualChanged;
            resGrid.Controls.Add(_cmbDlssPreset, 3, 1);

            resGrid.Controls.Add(CreateGridLabel("目标帧率上限"), 0, 2);
            _cmbFps = CreateDockedCombo(new OptionItem[]
            {
                new OptionItem("60", "60 FPS (推荐解锁上限)"),
                new OptionItem("30", "30 FPS (主机原生节奏)"),
                new OptionItem("45", "45 FPS (稳帧折中)"),
                new OptionItem("90", "90 FPS"),
                new OptionItem("120", "120 FPS"),
                new OptionItem("0", "原版默认 (不改帧率补丁)")
            });
            _cmbFps.SelectedIndexChanged += OnUserManualChanged;
            resGrid.Controls.Add(_cmbFps, 1, 2);

            _chkFrameGen = CreateDockedCheckBox("启用 DLSS 帧生成 (RTX 40/50 系显卡)");
            _chkFrameGen.CheckedChanged += OnUserManualChanged;
            resGrid.Controls.Add(_chkFrameGen, 2, 2);
            resGrid.SetColumnSpan(_chkFrameGen, 2);

            // Card 3: settings.xml Detail Tuning
            CardPanel cardDetail = CreateStackCard(stack, "游戏画面细节覆写 (settings.xml)", S(162));
            TableLayoutPanel detGrid = CreateCardGrid(cardDetail, 6, 4, new float[] { 128, -50, 52, 128, -50, 52 }, new int[] { 26, 36, 32, 22 });

            _chkCustomGfx = CreateDockedCheckBox("启用画质细节调优 (取消勾选将自动还原原始 settings.xml.orig)");
            _chkCustomGfx.CheckedChanged += OnUserManualChanged;
            detGrid.Controls.Add(_chkCustomGfx, 0, 0);
            detGrid.SetColumnSpan(_chkCustomGfx, 6);

            detGrid.Controls.Add(CreateGridLabel("远景精细度 LOD"), 0, 1);
            _trkLod = CreateDockedTrackBar(60, 135, 100, 5);
            _trkLod.Scroll += OnUserManualChanged;
            detGrid.Controls.Add(_trkLod, 1, 1);
            _lblLodVal = CreateGridValueLabel("1.00");
            detGrid.Controls.Add(_lblLodVal, 2, 1);

            detGrid.Controls.Add(CreateGridLabel("草地密度 Grass"), 3, 1);
            _trkGrass = CreateDockedTrackBar(50, 100, 85, 5);
            _trkGrass.Scroll += OnUserManualChanged;
            detGrid.Controls.Add(_trkGrass, 4, 1);
            _lblGrassVal = CreateGridValueLabel("0.85");
            detGrid.Controls.Add(_lblGrassVal, 5, 1);

            detGrid.Controls.Add(CreateGridLabel("各向异性过滤"), 0, 2);
            _cmbAniso = CreateDockedCombo(new OptionItem[]
            {
                new OptionItem("16", "16x (远景最清晰)"),
                new OptionItem("8", "8x (均衡)"),
                new OptionItem("4", "4x"),
                new OptionItem("2", "2x"),
                new OptionItem("1", "关闭 (1x)")
            });
            _cmbAniso.SelectedIndexChanged += OnUserManualChanged;
            detGrid.Controls.Add(_cmbAniso, 1, 2);

            _chkDisableMotionBlur = CreateDockedCheckBox("关闭动态模糊");
            _chkDisableMotionBlur.CheckedChanged += OnUserManualChanged;
            detGrid.Controls.Add(_chkDisableMotionBlur, 2, 2);
            detGrid.SetColumnSpan(_chkDisableMotionBlur, 2);

            _chkDisableRtShadows = CreateDockedCheckBox("关闭动态光追阴影");
            _chkDisableRtShadows.CheckedChanged += OnUserManualChanged;
            detGrid.Controls.Add(_chkDisableRtShadows, 4, 2);
            detGrid.SetColumnSpan(_chkDisableRtShadows, 2);

            Label lblGfxHint = CreateHintLabel("提示：开启 DLSS 时，脚本会自动写入对应负 Mip 偏移并关闭游戏自带 FSR 锐化，避免画面过度锐化。");
            detGrid.Controls.Add(lblGfxHint, 0, 3);
            detGrid.SetColumnSpan(lblGfxHint, 6);

            return page;
        }

        private Panel BuildPerformancePage()
        {
            Panel page = new Panel();
            page.BackColor = Theme.BgWindow;

            TableLayoutPanel stack = CreatePageStack();
            page.Controls.Add(stack);

            CardPanel cardEngine = CreateStackCard(stack, "GPU 提交管线与底层内存重构开关", S(204));
            TableLayoutPanel engGrid = CreateCardGrid(cardEngine, 2, 5, new float[] { 148, -100 }, new int[] { 27, 27, 27, 34, 34 });

            _chkZeroShadow = CreateDockedCheckBox("启用 Zero-Shadow 零影子物理段共享 (减少拷贝与卡顿，画面闪烁时可取消)");
            _chkZeroShadow.CheckedChanged += OnSettingChanged;
            engGrid.Controls.Add(_chkZeroShadow, 0, 0);
            engGrid.SetColumnSpan(_chkZeroShadow, 2);

            _chkUploadQueue = CreateDockedCheckBox("启用异步 COPY 缓冲上传队列 (Batch 3，大块缓冲走独立拷贝队列)");
            _chkUploadQueue.CheckedChanged += OnSettingChanged;
            engGrid.Controls.Add(_chkUploadQueue, 0, 1);
            engGrid.SetColumnSpan(_chkUploadQueue, 2);

            _chkNarrowBarriers = CreateDockedCheckBox("启用细粒度 Enhanced Barriers 屏障 (Batch 3，减少全局 GPU 停顿)");
            _chkNarrowBarriers.CheckedChanged += OnSettingChanged;
            engGrid.Controls.Add(_chkNarrowBarriers, 0, 2);
            engGrid.SetColumnSpan(_chkNarrowBarriers, 2);

            engGrid.Controls.Add(CreateGridLabel("常量堆驻留策略"), 0, 3);
            _cmbConstMode = CreateDockedCombo(new OptionItem[]
            {
                new OptionItem("local", "本地 GDDR6 + 延迟脏页比对 (PCIe x8 显卡推荐)"),
                new OptionItem("port", "跨总线 PortConstants + WC_BAR (A/B 对照模式)")
            });
            _cmbConstMode.SelectedIndexChanged += OnSettingChanged;
            engGrid.Controls.Add(_cmbConstMode, 1, 3);

            engGrid.Controls.Add(CreateGridLabel("动态 Mip-0 降级"), 0, 4);
            _cmbAdaptiveMips = CreateDockedCombo(new OptionItem[]
            {
                new OptionItem("auto", "自动识别显存 (16 GB 关闭 / 8 GB 开启)"),
                new OptionItem("1", "强制开启 (显存高压时暂缓 Mip-0 防爆显存)"),
                new OptionItem("0", "强制关闭 (始终保留最高清 Mip-0 贴图)")
            });
            _cmbAdaptiveMips.SelectedIndexChanged += OnSettingChanged;
            engGrid.Controls.Add(_cmbAdaptiveMips, 1, 4);

            CardPanel cardBuild = CreateStackCard(stack, "管线编译、启动流程与构建版本", S(182));
            TableLayoutPanel bldGrid = CreateCardGrid(cardBuild, 2, 4, new float[] { 148, -100 }, new int[] { 34, 34, 29, 29 });

            bldGrid.Controls.Add(CreateGridLabel("管线等待上限"), 0, 0);
            _cmbPipelineWait = CreateDockedCombo(new OptionItem[]
            {
                new OptionItem("120", "120 ms (推荐，兼顾流畅度并防止 NPC 变白模)"),
                new OptionItem("250", "250 ms (更保守，进一步减少新材质漏画)"),
                new OptionItem("500", "500 ms (上游默认，切场景可能短暂顿卡)"),
                new OptionItem("24", "24 ms (极限压低卡顿，可能偶发未预热贴图缺失)")
            });
            _cmbPipelineWait.SelectedIndexChanged += OnSettingChanged;
            bldGrid.Controls.Add(_cmbPipelineWait, 1, 0);

            bldGrid.Controls.Add(CreateGridLabel("可执行构建版本"), 0, 1);
            _cmbBuild = CreateDockedCombo(new OptionItem[]
            {
                new OptionItem("release", "Release 发布版 (target\\release\\victory.exe)"),
                new OptionItem("diag", "Diag 诊断版 (target\\diag\\victory.exe)")
            });
            _cmbBuild.SelectedIndexChanged += OnSettingChanged;
            bldGrid.Controls.Add(_cmbBuild, 1, 1);

            _chkNoPrepare = CreateDockedCheckBox("跳过启动前着色器翻译与管线预热 (-NoPrepare，已预热过可直接秒进游戏)");
            _chkNoPrepare.CheckedChanged += OnSettingChanged;
            bldGrid.Controls.Add(_chkNoPrepare, 0, 2);
            bldGrid.SetColumnSpan(_chkNoPrepare, 2);

            _chkSkipPreflight = CreateDockedCheckBox("跳过启动前 DLSS 沙盒预检 (-SkipPreflight)");
            _chkSkipPreflight.CheckedChanged += OnSettingChanged;
            bldGrid.Controls.Add(_chkSkipPreflight, 0, 3);
            bldGrid.SetColumnSpan(_chkSkipPreflight, 2);

            return page;
        }

        private Panel BuildVisualPage()
        {
            Panel page = new Panel();
            page.BackColor = Theme.BgWindow;

            TableLayoutPanel stack = CreatePageStack();
            page.Controls.Add(stack);

            CardPanel cardFixes = CreateStackCard(stack, "N 卡画面异常修复", S(172));
            TableLayoutPanel fixGrid = CreateCardGrid(cardFixes, 1, 4, new float[] { -100 }, new int[] { 30, 30, 30, 26 });

            _chkFixWaterBlocks = CreateDockedCheckBox("自动屏蔽 N 卡 Wave32 海水黑方块着色器 (推荐，额外节省约 15 ms GPU)");
            _chkFixWaterBlocks.CheckedChanged += OnSettingChanged;
            fixGrid.Controls.Add(_chkFixWaterBlocks, 0, 0);

            _chkBvhMiss = CreateDockedCheckBox("开启 BVH_MISS 快速路径 (无光追时跳过未构建加速结构读取)");
            _chkBvhMiss.CheckedChanged += OnSettingChanged;
            fixGrid.Controls.Add(_chkBvhMiss, 0, 1);

            _chkNanScrub = CreateDockedCheckBox("开启着色器 NaN/Inf 清理 (防止偶发高光炸屏与白块)");
            _chkNanScrub.CheckedChanged += OnSettingChanged;
            fixGrid.Controls.Add(_chkNanScrub, 0, 2);

            fixGrid.Controls.Add(CreateHintLabel("说明：以上修复均针对 NVIDIA RTX 实测验证；取消勾选海水屏蔽等同于传入 -KeepWaterLight。"), 0, 3);

            CardPanel cardLight = CreateStackCard(stack, "无光追环境光补偿与通透度微调", S(176));
            TableLayoutPanel lgtGrid = CreateCardGrid(cardLight, 4, 3, new float[] { 128, 240, 58, -100 }, new int[] { 40, 40, 34 });

            lgtGrid.Controls.Add(CreateGridLabel("环境光强度"), 0, 0);
            _trkAmbient = CreateDockedTrackBar(0, 150, 80, 10);
            _trkAmbient.Scroll += OnSettingChanged;
            lgtGrid.Controls.Add(_trkAmbient, 1, 0);
            _lblAmbientVal = CreateGridValueLabel("0.80");
            lgtGrid.Controls.Add(_lblAmbientVal, 2, 0);
            lgtGrid.Controls.Add(CreateHintLabel("推荐 0.80，防止无光追室内与人物背光面死黑"), 3, 0);

            lgtGrid.Controls.Add(CreateGridLabel("大气散射雾上限"), 0, 1);
            _trkAmbientAir = CreateDockedTrackBar(0, 200, 50, 10);
            _trkAmbientAir.Scroll += OnSettingChanged;
            lgtGrid.Controls.Add(_trkAmbientAir, 1, 1);
            _lblAmbientAirVal = CreateGridValueLabel("0.50");
            lgtGrid.Controls.Add(_lblAmbientAirVal, 2, 1);
            lgtGrid.Controls.Add(CreateHintLabel("推荐 0.50，数值越低室内越通透不发白雾"), 3, 1);

            _chkAmbientSpecular = CreateDockedCheckBox("启用环境镜面反射补全 (VICTORY_AMBIENT_SPECULAR=1，金属与地面更有质感)");
            _chkAmbientSpecular.CheckedChanged += OnSettingChanged;
            lgtGrid.Controls.Add(_chkAmbientSpecular, 0, 2);
            lgtGrid.SetColumnSpan(_chkAmbientSpecular, 4);

            return page;
        }

        private Panel BuildAdvancedPage()
        {
            Panel page = new Panel();
            page.BackColor = Theme.BgWindow;

            TableLayoutPanel stack = CreatePageStack();
            page.Controls.Add(stack);

            CardPanel cardMon = CreateStackCard(stack, "实机性能监控悬浮窗与诊断报告", S(110));
            TableLayoutPanel monGrid = CreateCardGrid(cardMon, 1, 2, new float[] { -100 }, new int[] { 32, 26 });

            _chkMonitor = CreateDockedCheckBox("随游戏启动透明点击穿透监控悬浮窗 (显示 FPS / 显存 / 温度，F8 打标截图，F9 导出报告)");
            _chkMonitor.CheckedChanged += OnSettingChanged;
            monGrid.Controls.Add(_chkMonitor, 0, 0);

            monGrid.Controls.Add(CreateHintLabel("退出游戏后会自动生成诊断报告至 %LOCALAPPDATA%\\victory\\telemetry\\report-*.md。"), 0, 1);

            CardPanel cardEnv = CreateStackCard(stack, "自定义附加环境变量 (自动合入 -More 参数)", S(276));
            TableLayoutPanel envGrid = CreateCardGrid(cardEnv, 1, 3, new float[] { -100 }, new int[] { 26, 162, 26 });

            Label lblEnvDesc = CreateGridLabel("每行一条 KEY=VALUE，支持 # 注释行。此处变量优先级最高，可覆盖上方任意默认开关：");
            envGrid.Controls.Add(lblEnvDesc, 0, 0);

            _txtExtraEnv = new TextBox();
            _txtExtraEnv.Dock = DockStyle.Fill;
            _txtExtraEnv.Multiline = true;
            _txtExtraEnv.ScrollBars = ScrollBars.Vertical;
            _txtExtraEnv.AcceptsReturn = true;
            _txtExtraEnv.BackColor = Theme.BgInput;
            _txtExtraEnv.ForeColor = Theme.TextPrimary;
            _txtExtraEnv.BorderStyle = BorderStyle.FixedSingle;
            _txtExtraEnv.Font = Theme.FontMono;
            _txtExtraEnv.Margin = new Padding(0, S(4), 0, S(4));
            _txtExtraEnv.TextChanged += OnSettingChanged;
            envGrid.Controls.Add(_txtExtraEnv, 0, 1);

            envGrid.Controls.Add(CreateHintLabel("示例：VICTORY_TEXTURE_ROOM_PERCENT=90    或    VICTORY_SETTINGS_DUMP=D:\\settings.txt"), 0, 2);

            return page;
        }

        private Panel BuildFooterPanel()
        {
            Panel footer = new Panel();
            footer.Height = S(104);
            footer.BackColor = Theme.BgSidebar;
            footer.Padding = new Padding(S(16), S(6), S(16), S(8));
            footer.Paint += delegate(object s, PaintEventArgs e)
            {
                using (Pen pen = new Pen(Theme.Border, 1))
                {
                    e.Graphics.DrawLine(pen, 0, 0, footer.Width, 0);
                }
            };

            TableLayoutPanel rows = new TableLayoutPanel();
            rows.Dock = DockStyle.Fill;
            rows.ColumnCount = 1;
            rows.RowCount = 3;
            rows.RowStyles.Add(new RowStyle(SizeType.Absolute, S(22)));
            rows.RowStyles.Add(new RowStyle(SizeType.Absolute, S(26)));
            rows.RowStyles.Add(new RowStyle(SizeType.Percent, 100));
            rows.BackColor = Color.Transparent;
            footer.Controls.Add(rows);

            // Row 0: Preview title + copy button
            Panel rowTop = new Panel();
            rowTop.Dock = DockStyle.Fill;
            rowTop.BackColor = Color.Transparent;

            Label lblPreview = new Label();
            lblPreview.Text = "实时启动命令预览：";
            lblPreview.Font = Theme.FontSmall;
            lblPreview.ForeColor = Theme.TextMuted;
            lblPreview.Dock = DockStyle.Left;
            lblPreview.AutoSize = true;
            lblPreview.TextAlign = ContentAlignment.MiddleLeft;
            rowTop.Controls.Add(lblPreview);

            Button btnCopy = new Button();
            btnCopy.Text = "复制命令";
            btnCopy.Font = Theme.FontSmall;
            btnCopy.Dock = DockStyle.Right;
            btnCopy.Width = S(96);
            btnCopy.FlatStyle = FlatStyle.Flat;
            btnCopy.FlatAppearance.BorderSize = 1;
            btnCopy.FlatAppearance.BorderColor = Theme.Border;
            btnCopy.BackColor = Theme.BgCard;
            btnCopy.ForeColor = Theme.TextPrimary;
            btnCopy.Cursor = Cursors.Hand;
            btnCopy.MouseEnter += delegate { btnCopy.BackColor = Theme.BgHover; };
            btnCopy.MouseLeave += delegate { btnCopy.BackColor = Theme.BgCard; };
            btnCopy.Click += delegate
            {
                try
                {
                    Clipboard.SetText(_txtCmdPreview.Text);
                    _lblFooterHint.Text = "已将完整 PowerShell 启动命令复制到剪贴板。";
                    _lblFooterHint.ForeColor = Theme.StatusOk;
                }
                catch { }
            };
            rowTop.Controls.Add(btnCopy);
            rows.Controls.Add(rowTop, 0, 0);

            // Row 1: Command preview box
            _txtCmdPreview = new TextBox();
            _txtCmdPreview.Dock = DockStyle.Fill;
            _txtCmdPreview.ReadOnly = true;
            _txtCmdPreview.BackColor = Theme.BgInput;
            _txtCmdPreview.ForeColor = Color.FromArgb(147, 197, 253);
            _txtCmdPreview.BorderStyle = BorderStyle.FixedSingle;
            _txtCmdPreview.Font = Theme.FontMono;
            _txtCmdPreview.Margin = new Padding(0, S(2), 0, S(4));
            rows.Controls.Add(_txtCmdPreview, 0, 1);

            // Row 2: Hint text left + Action buttons right
            TableLayoutPanel rowBottom = new TableLayoutPanel();
            rowBottom.Dock = DockStyle.Fill;
            rowBottom.ColumnCount = 3;
            rowBottom.RowCount = 1;
            rowBottom.ColumnStyles.Add(new ColumnStyle(SizeType.Percent, 100));
            rowBottom.ColumnStyles.Add(new ColumnStyle(SizeType.Absolute, S(156)));
            rowBottom.ColumnStyles.Add(new ColumnStyle(SizeType.Absolute, S(186)));
            rowBottom.BackColor = Color.Transparent;

            _lblFooterHint = new Label();
            _lblFooterHint.Text = "配置会自动保存；点击“开始游戏”将在独立控制台启动并输出实时日志。";
            _lblFooterHint.Font = Theme.FontSmall;
            _lblFooterHint.ForeColor = Theme.TextSecondary;
            _lblFooterHint.Dock = DockStyle.Fill;
            _lblFooterHint.TextAlign = ContentAlignment.MiddleLeft;
            _lblFooterHint.AutoEllipsis = true;
            rowBottom.Controls.Add(_lblFooterHint, 0, 0);

            _btnPrepare = new Button();
            _btnPrepare.Text = "仅预热着色器";
            _btnPrepare.Font = Theme.FontBodyBold;
            _btnPrepare.Dock = DockStyle.Fill;
            _btnPrepare.Margin = new Padding(S(8), S(3), S(6), S(2));
            _btnPrepare.FlatStyle = FlatStyle.Flat;
            _btnPrepare.FlatAppearance.BorderSize = 1;
            _btnPrepare.FlatAppearance.BorderColor = Theme.BorderActive;
            _btnPrepare.BackColor = Theme.AccentSoft;
            _btnPrepare.ForeColor = Theme.TextPrimary;
            _btnPrepare.Cursor = Cursors.Hand;
            _btnPrepare.Click += delegate { LaunchGame(true); };
            rowBottom.Controls.Add(_btnPrepare, 1, 0);

            _btnPlay = new Button();
            _btnPlay.Text = "开始游戏";
            _btnPlay.Font = new Font("Microsoft YaHei UI", 10.5f, FontStyle.Bold);
            _btnPlay.Dock = DockStyle.Fill;
            _btnPlay.Margin = new Padding(S(6), S(3), 0, S(2));
            _btnPlay.FlatStyle = FlatStyle.Flat;
            _btnPlay.FlatAppearance.BorderSize = 0;
            _btnPlay.BackColor = Theme.PlayGreen;
            _btnPlay.ForeColor = Color.White;
            _btnPlay.Cursor = Cursors.Hand;
            _btnPlay.MouseEnter += delegate { _btnPlay.BackColor = Theme.PlayGreenHover; };
            _btnPlay.MouseLeave += delegate { _btnPlay.BackColor = Theme.PlayGreen; };
            _btnPlay.Click += delegate { LaunchGame(false); };
            rowBottom.Controls.Add(_btnPlay, 2, 0);

            rows.Controls.Add(rowBottom, 0, 2);

            return footer;
        }

        private TableLayoutPanel CreatePageStack()
        {
            TableLayoutPanel stack = new TableLayoutPanel();
            stack.Dock = DockStyle.Top;
            stack.AutoSize = true;
            stack.AutoSizeMode = AutoSizeMode.GrowAndShrink;
            stack.ColumnCount = 1;
            stack.ColumnStyles.Add(new ColumnStyle(SizeType.Percent, 100));
            stack.BackColor = Theme.BgWindow;
            return stack;
        }

        private CardPanel CreateStackCard(TableLayoutPanel stack, string title, int heightPx)
        {
            int rowIdx = stack.RowCount;
            stack.RowCount = rowIdx + 1;
            stack.RowStyles.Add(new RowStyle(SizeType.AutoSize));

            CardPanel card = new CardPanel();
            card.Dock = DockStyle.Top;
            card.Height = heightPx;
            card.Margin = new Padding(0, 0, 0, S(8));
            card.Padding = new Padding(S(14), S(8), S(14), S(8));

            Label lbl = new Label();
            lbl.Text = title;
            lbl.Font = Theme.FontSection;
            lbl.ForeColor = Theme.TextPrimary;
            lbl.Dock = DockStyle.Top;
            lbl.Height = S(24);
            lbl.TextAlign = ContentAlignment.MiddleLeft;
            card.Controls.Add(lbl);

            stack.Controls.Add(card, 0, rowIdx);
            return card;
        }

        // Negative column width values represent Percent weights; positive values represent DPI-scaled Absolute widths.
        private TableLayoutPanel CreateCardGrid(CardPanel card, int cols, int rows, float[] colSpecs, int[] rowHeights)
        {
            TableLayoutPanel grid = new TableLayoutPanel();
            grid.Dock = DockStyle.Fill;
            grid.ColumnCount = cols;
            grid.RowCount = rows;
            grid.BackColor = Color.Transparent;
            grid.Margin = new Padding(0, S(4), 0, 0);

            for (int c = 0; c < cols; c++)
            {
                if (colSpecs[c] < 0)
                {
                    grid.ColumnStyles.Add(new ColumnStyle(SizeType.Percent, -colSpecs[c]));
                }
                else
                {
                    grid.ColumnStyles.Add(new ColumnStyle(SizeType.Absolute, S((int)colSpecs[c])));
                }
            }
            for (int r = 0; r < rows; r++)
            {
                grid.RowStyles.Add(new RowStyle(SizeType.Absolute, S(rowHeights[r])));
            }

            card.Controls.Add(grid);
            grid.BringToFront();
            return grid;
        }

        private Label CreateGridLabel(string text)
        {
            Label lbl = new Label();
            lbl.Text = text;
            lbl.Font = Theme.FontBody;
            lbl.ForeColor = Theme.TextSecondary;
            lbl.Dock = DockStyle.Fill;
            lbl.TextAlign = ContentAlignment.MiddleLeft;
            lbl.AutoEllipsis = true;
            return lbl;
        }

        private Label CreateGridValueLabel(string text)
        {
            Label lbl = new Label();
            lbl.Text = text;
            lbl.Font = Theme.FontBodyBold;
            lbl.ForeColor = Color.FromArgb(147, 197, 253);
            lbl.Dock = DockStyle.Fill;
            lbl.TextAlign = ContentAlignment.MiddleCenter;
            return lbl;
        }

        private Label CreateHintLabel(string text)
        {
            Label lbl = new Label();
            lbl.Text = text;
            lbl.Font = Theme.FontSmall;
            lbl.ForeColor = Theme.TextMuted;
            lbl.Dock = DockStyle.Fill;
            lbl.TextAlign = ContentAlignment.MiddleLeft;
            lbl.AutoEllipsis = true;
            return lbl;
        }

        private TextBox CreateDockedTextBox()
        {
            TextBox tb = new TextBox();
            tb.Dock = DockStyle.Fill;
            tb.Margin = new Padding(S(4), S(6), S(8), S(4));
            tb.BackColor = Theme.BgInput;
            tb.ForeColor = Theme.TextPrimary;
            tb.BorderStyle = BorderStyle.FixedSingle;
            tb.Font = Theme.FontBody;
            return tb;
        }

        private DarkComboBox CreateDockedCombo(OptionItem[] items)
        {
            DarkComboBox cb = new DarkComboBox(_dpi);
            cb.Dock = DockStyle.Fill;
            cb.Margin = new Padding(S(4), S(6), S(12), S(4));
            foreach (OptionItem item in items) cb.Items.Add(item);
            if (cb.Items.Count > 0) cb.SelectedIndex = 0;
            return cb;
        }

        private CheckBox CreateDockedCheckBox(string text)
        {
            CheckBox chk = new CheckBox();
            chk.Text = text;
            chk.Dock = DockStyle.Fill;
            chk.Margin = new Padding(S(2), S(2), S(8), S(2));
            chk.ForeColor = Theme.TextPrimary;
            chk.Font = Theme.FontBody;
            chk.BackColor = Color.Transparent;
            chk.Cursor = Cursors.Hand;
            return chk;
        }

        private TrackBar CreateDockedTrackBar(int min, int max, int val, int freq)
        {
            TrackBar trk = new TrackBar();
            trk.AutoSize = false;
            trk.Dock = DockStyle.Fill;
            trk.Height = S(28);
            trk.Margin = new Padding(S(2), S(7), S(2), S(4));
            trk.Minimum = min;
            trk.Maximum = max;
            trk.Value = Math.Max(min, Math.Min(max, val));
            trk.TickFrequency = freq;
            trk.TickStyle = TickStyle.None;
            trk.BackColor = Theme.BgCard;
            return trk;
        }

        private Button CreateDockedGhostButton(string text)
        {
            Button btn = new Button();
            btn.Text = text;
            btn.Font = Theme.FontSmall;
            btn.Dock = DockStyle.Fill;
            btn.Margin = new Padding(0, S(4), 0, S(2));
            btn.FlatStyle = FlatStyle.Flat;
            btn.FlatAppearance.BorderSize = 1;
            btn.FlatAppearance.BorderColor = Theme.Border;
            btn.BackColor = Theme.BgCard;
            btn.ForeColor = Theme.TextPrimary;
            btn.Cursor = Cursors.Hand;
            btn.MouseEnter += delegate { btn.BackColor = Theme.BgHover; };
            btn.MouseLeave += delegate { btn.BackColor = Theme.BgCard; };
            return btn;
        }

        public void SwitchPage(int index)
        {
            if (index < 0 || index >= _pages.Count) return;
            for (int i = 0; i < _pages.Count; i++)
            {
                bool active = i == index;
                _pages[i].Visible = active;
                Button b = _navButtons[i];
                b.BackColor = active ? Theme.AccentSoft : Theme.BgSidebar;
                b.ForeColor = active ? Theme.TextPrimary : Theme.TextSecondary;
                b.FlatAppearance.BorderColor = active ? Theme.BorderActive : Theme.BgSidebar;
            }
        }

        private void ApplyPreset(string key)
        {
            _updatingUi = true;
            _activePreset = key;
            if (key == "quality")
            {
                SelectCombo(_cmbConsole, "series-x");
                SelectCombo(_cmbRes, "1440");
                SelectCombo(_cmbDlss, "quality");
                SelectCombo(_cmbDlssPreset, "k");
                _chkFrameGen.Checked = true;
                SelectCombo(_cmbFps, "60");
                _chkCustomGfx.Checked = true;
                _trkLod.Value = 115;
                _trkGrass.Value = 100;
                SelectCombo(_cmbAniso, "16");
                _chkDisableMotionBlur.Checked = true;
                _chkDisableRtShadows.Checked = true;
            }
            else if (key == "balanced")
            {
                SelectCombo(_cmbConsole, "series-x");
                SelectCombo(_cmbRes, "1440");
                SelectCombo(_cmbDlss, "balanced");
                SelectCombo(_cmbDlssPreset, "k");
                _chkFrameGen.Checked = true;
                SelectCombo(_cmbFps, "60");
                _chkCustomGfx.Checked = true;
                _trkLod.Value = _detectedVramGb >= 14 || _detectedVramGb == 0 ? 100 : 90;
                _trkGrass.Value = _detectedVramGb >= 14 || _detectedVramGb == 0 ? 85 : 75;
                SelectCombo(_cmbAniso, "16");
                _chkDisableMotionBlur.Checked = true;
                _chkDisableRtShadows.Checked = true;
            }
            else if (key == "performance")
            {
                SelectCombo(_cmbConsole, "series-x");
                SelectCombo(_cmbRes, "1440");
                SelectCombo(_cmbDlss, "performance");
                SelectCombo(_cmbDlssPreset, "k");
                _chkFrameGen.Checked = true;
                SelectCombo(_cmbFps, "60");
                _chkCustomGfx.Checked = true;
                _trkLod.Value = 85;
                _trkGrass.Value = 65;
                SelectCombo(_cmbAniso, "8");
                _chkDisableMotionBlur.Checked = true;
                _chkDisableRtShadows.Checked = true;
            }
            else if (key == "seriess")
            {
                SelectCombo(_cmbConsole, "series-s");
                SelectCombo(_cmbRes, "1440");
                SelectCombo(_cmbDlss, "off");
                _chkFrameGen.Checked = false;
                SelectCombo(_cmbFps, "60");
                _chkCustomGfx.Checked = true;
                _trkLod.Value = 85;
                _trkGrass.Value = 70;
                SelectCombo(_cmbAniso, "8");
                _chkDisableMotionBlur.Checked = true;
                _chkDisableRtShadows.Checked = true;
            }
            _updatingUi = false;
            UpdatePresetHighlights();
            RefreshControlStates();
            UpdateCommandPreview();
            SaveToStore();
        }

        private void ResetToDefaults()
        {
            _updatingUi = true;
            _chkZeroShadow.Checked = true;
            _chkUploadQueue.Checked = true;
            _chkNarrowBarriers.Checked = true;
            SelectCombo(_cmbConstMode, "local");
            SelectCombo(_cmbAdaptiveMips, "auto");
            SelectCombo(_cmbPipelineWait, "120");
            SelectCombo(_cmbBuild, "release");
            _chkNoPrepare.Checked = false;
            _chkSkipPreflight.Checked = false;
            _chkFixWaterBlocks.Checked = true;
            _trkAmbient.Value = 80;
            _trkAmbientAir.Value = 50;
            _chkAmbientSpecular.Checked = true;
            _chkBvhMiss.Checked = true;
            _chkNanScrub.Checked = true;
            _chkMonitor.Checked = true;
            _txtExtraEnv.Text = "";
            _updatingUi = false;
            ApplyPreset("balanced");
            _lblFooterHint.Text = "已恢复全部默认推荐配置。";
            _lblFooterHint.ForeColor = Theme.StatusOk;
        }

        private void LoadFromStore()
        {
            _updatingUi = true;

            string defaultGameDir = HardwareProbe.ReadGameDirFromToml(_repoRoot);
            _txtGameDir.Text = _store.Get("game_dir", defaultGameDir);

            string envSl = Environment.GetEnvironmentVariable("VICTORY_STREAMLINE_DIR");
            string defaultSl = !string.IsNullOrEmpty(envSl)
                ? envSl
                : (Directory.Exists(@"C:\dev\sdk\streamline-sdk-v2.14.16\bin\x64")
                    ? @"C:\dev\sdk\streamline-sdk-v2.14.16\bin\x64"
                    : "");
            _txtStreamlineDir.Text = _store.Get("streamline_dir", defaultSl);

            _activePreset = _store.Get("preset", "balanced");
            SelectCombo(_cmbConsole, _store.Get("console", "series-x"));
            SelectCombo(_cmbRes, _store.Get("res", "1440"));
            SelectCombo(_cmbDlss, _store.Get("dlss", "balanced"));
            SelectCombo(_cmbDlssPreset, _store.Get("dlss_preset", "k"));
            _chkFrameGen.Checked = _store.GetBool("frame_gen", true);
            SelectCombo(_cmbFps, _store.Get("fps", "60"));

            _chkCustomGfx.Checked = _store.GetBool("custom_gfx", true);
            _trkLod.Value = Clamp(_store.GetInt("lod_scale", _detectedVramGb >= 14 || _detectedVramGb == 0 ? 100 : 90), _trkLod.Minimum, _trkLod.Maximum);
            _trkGrass.Value = Clamp(_store.GetInt("grass_lod", _detectedVramGb >= 14 || _detectedVramGb == 0 ? 85 : 75), _trkGrass.Minimum, _trkGrass.Maximum);
            SelectCombo(_cmbAniso, _store.Get("aniso", "16"));
            _chkDisableMotionBlur.Checked = _store.GetBool("disable_motion_blur", true);
            _chkDisableRtShadows.Checked = _store.GetBool("disable_rt_shadows", true);

            _chkZeroShadow.Checked = _store.GetBool("zero_shadow", true);
            _chkUploadQueue.Checked = _store.GetBool("upload_queue", true);
            _chkNarrowBarriers.Checked = _store.GetBool("narrow_barriers", true);
            SelectCombo(_cmbConstMode, _store.Get("const_mode", "local"));
            SelectCombo(_cmbAdaptiveMips, _store.Get("adaptive_mips", "auto"));
            SelectCombo(_cmbPipelineWait, _store.Get("pipeline_wait", "120"));
            SelectCombo(_cmbBuild, _store.Get("build", "release"));
            _chkNoPrepare.Checked = _store.GetBool("no_prepare", false);
            _chkSkipPreflight.Checked = _store.GetBool("skip_preflight", false);

            _chkFixWaterBlocks.Checked = _store.GetBool("fix_water_blocks", true);
            _trkAmbient.Value = Clamp(_store.GetInt("ambient", 80), _trkAmbient.Minimum, _trkAmbient.Maximum);
            _trkAmbientAir.Value = Clamp(_store.GetInt("ambient_air", 50), _trkAmbientAir.Minimum, _trkAmbientAir.Maximum);
            _chkAmbientSpecular.Checked = _store.GetBool("ambient_specular", true);
            _chkBvhMiss.Checked = _store.GetBool("bvh_miss", true);
            _chkNanScrub.Checked = _store.GetBool("nan_scrub", true);

            _chkMonitor.Checked = _store.GetBool("monitor", true);
            _txtExtraEnv.Text = _store.Get("extra_env", "");

            _updatingUi = false;
            UpdatePresetHighlights();
        }

        private void SaveToStore()
        {
            if (_readOnlyStore) return;
            _store.Set("game_dir", _txtGameDir.Text.Trim());
            _store.Set("streamline_dir", _txtStreamlineDir.Text.Trim());
            _store.Set("preset", _activePreset);
            _store.Set("console", SelectedValue(_cmbConsole));
            _store.Set("res", SelectedValue(_cmbRes));
            _store.Set("dlss", SelectedValue(_cmbDlss));
            _store.Set("dlss_preset", SelectedValue(_cmbDlssPreset));
            _store.SetBool("frame_gen", _chkFrameGen.Checked);
            _store.Set("fps", SelectedValue(_cmbFps));

            _store.SetBool("custom_gfx", _chkCustomGfx.Checked);
            _store.Set("lod_scale", _trkLod.Value.ToString(CultureInfo.InvariantCulture));
            _store.Set("grass_lod", _trkGrass.Value.ToString(CultureInfo.InvariantCulture));
            _store.Set("aniso", SelectedValue(_cmbAniso));
            _store.SetBool("disable_motion_blur", _chkDisableMotionBlur.Checked);
            _store.SetBool("disable_rt_shadows", _chkDisableRtShadows.Checked);

            _store.SetBool("zero_shadow", _chkZeroShadow.Checked);
            _store.SetBool("upload_queue", _chkUploadQueue.Checked);
            _store.SetBool("narrow_barriers", _chkNarrowBarriers.Checked);
            _store.Set("const_mode", SelectedValue(_cmbConstMode));
            _store.Set("adaptive_mips", SelectedValue(_cmbAdaptiveMips));
            _store.Set("pipeline_wait", SelectedValue(_cmbPipelineWait));
            _store.Set("build", SelectedValue(_cmbBuild));
            _store.SetBool("no_prepare", _chkNoPrepare.Checked);
            _store.SetBool("skip_preflight", _chkSkipPreflight.Checked);

            _store.SetBool("fix_water_blocks", _chkFixWaterBlocks.Checked);
            _store.Set("ambient", _trkAmbient.Value.ToString(CultureInfo.InvariantCulture));
            _store.Set("ambient_air", _trkAmbientAir.Value.ToString(CultureInfo.InvariantCulture));
            _store.SetBool("ambient_specular", _chkAmbientSpecular.Checked);
            _store.SetBool("bvh_miss", _chkBvhMiss.Checked);
            _store.SetBool("nan_scrub", _chkNanScrub.Checked);

            _store.SetBool("monitor", _chkMonitor.Checked);
            _store.Set("extra_env", _txtExtraEnv.Text);
            _store.Save();
        }

        private void OnUserManualChanged(object sender, EventArgs e)
        {
            if (_updatingUi) return;
            _activePreset = "custom";
            UpdatePresetHighlights();
            OnSettingChanged(sender, e);
        }

        private void OnSettingChanged(object sender, EventArgs e)
        {
            if (_updatingUi) return;
            RefreshControlStates();
            UpdateCommandPreview();
            RefreshEnvironmentStatus();
            SaveToStore();
        }

        private void UpdatePresetHighlights()
        {
            foreach (KeyValuePair<string, Button> kv in _presetButtons)
            {
                bool active = kv.Key == _activePreset;
                kv.Value.BackColor = active ? Theme.AccentSoft : Theme.BgCard;
                kv.Value.FlatAppearance.BorderColor = active ? Theme.BorderActive : Theme.Border;
                kv.Value.ForeColor = active ? Color.White : Theme.TextSecondary;
            }
        }

        private void RefreshControlStates()
        {
            bool isSeriesS = SelectedValue(_cmbConsole) == "series-s";
            bool dlssOn = !isSeriesS && SelectedValue(_cmbDlss) != "off";

            _cmbRes.Enabled = !isSeriesS;
            _cmbDlss.Enabled = !isSeriesS;
            _cmbDlssPreset.Enabled = dlssOn;
            _chkFrameGen.Enabled = dlssOn;

            bool customGfx = _chkCustomGfx.Checked;
            _trkLod.Enabled = customGfx;
            _trkGrass.Enabled = customGfx;
            _cmbAniso.Enabled = customGfx;
            _chkDisableMotionBlur.Enabled = customGfx;
            _chkDisableRtShadows.Enabled = customGfx;

            bool portConst = SelectedValue(_cmbConstMode) == "port";
            _cmbConstMode.Enabled = _chkZeroShadow.Checked;
            _chkUploadQueue.Enabled = !(_chkZeroShadow.Checked && portConst);

            _lblLodVal.Text = (_trkLod.Value / 100.0).ToString("0.00", CultureInfo.InvariantCulture);
            _lblGrassVal.Text = (_trkGrass.Value / 100.0).ToString("0.00", CultureInfo.InvariantCulture);
            _lblAmbientVal.Text = (_trkAmbient.Value / 100.0).ToString("0.00", CultureInfo.InvariantCulture);
            _lblAmbientAirVal.Text = (_trkAmbientAir.Value / 100.0).ToString("0.00", CultureInfo.InvariantCulture);
        }

        private void RefreshEnvironmentStatus()
        {
            string build = SelectedValue(_cmbBuild);
            string victoryExe = Path.Combine(_repoRoot, @"target\" + build + @"\victory.exe");
            if (File.Exists(victoryExe))
            {
                _lblStatusExe.Text = string.Format("● 引擎就绪：target\\{0}\\victory.exe", build);
                _lblStatusExe.ForeColor = Theme.StatusOk;
            }
            else
            {
                _lblStatusExe.Text = string.Format("▲ 未找到 target\\{0}\\victory.exe (请先编译)", build);
                _lblStatusExe.ForeColor = Theme.StatusWarn;
            }

            string slDir = _txtStreamlineDir.Text.Trim();
            if (string.IsNullOrEmpty(slDir)) slDir = @"C:\dev\sdk\streamline-sdk-v2.14.16\bin\x64";
            if (File.Exists(Path.Combine(slDir, "sl.interposer.dll")))
            {
                _lblStatusDlss.Text = "● Streamline DLSS SDK 已检测到";
                _lblStatusDlss.ForeColor = Theme.StatusOk;
            }
            else
            {
                _lblStatusDlss.Text = "▲ 未检测到 Streamline SDK (启动 DLSS 时自动降级或请指定目录)";
                _lblStatusDlss.ForeColor = Theme.StatusWarn;
            }
        }

        public string BuildPowerShellCommand(bool prepareOnly)
        {
            StringBuilder sb = new StringBuilder();
            string scriptPath = File.Exists(_launcherScript) ? _launcherScript : @".\scripts\play-rtx4060ti-12600kf.ps1";
            sb.Append("& ").Append(PsQuote(scriptPath));

            string gameDir = _txtGameDir.Text.Trim();
            sb.Append(" -Exe ").Append(PsQuote(string.IsNullOrEmpty(gameDir) ? "<请选择游戏目录>" : gameDir));

            string build = SelectedValue(_cmbBuild);
            if (build != "release") sb.Append(" -Build ").Append(PsQuote(build));

            bool isSeriesS = SelectedValue(_cmbConsole) == "series-s";
            if (isSeriesS)
            {
                sb.Append(" -SeriesS -Dlss 'off'");
            }
            else
            {
                string res = SelectedValue(_cmbRes);
                string dlss = SelectedValue(_cmbDlss);
                sb.Append(" -Res ").Append(PsQuote(res));
                sb.Append(" -Dlss ").Append(PsQuote(dlss));
                if (dlss != "off" && !_chkFrameGen.Checked)
                {
                    sb.Append(" -NoFrameGen");
                }
            }

            sb.Append(" -Fps ").Append(SelectedValue(_cmbFps));

            if (!_chkCustomGfx.Checked)
            {
                sb.Append(" -StockGraphics");
            }
            else
            {
                string lodStr = (_trkLod.Value / 100.0).ToString("0.000000", CultureInfo.InvariantCulture);
                string grassStr = (_trkGrass.Value / 100.0).ToString("0.000000", CultureInfo.InvariantCulture);
                sb.Append(" -LodScale ").Append(PsQuote(lodStr));
                sb.Append(" -GrassLod ").Append(PsQuote(grassStr));
                sb.Append(" -Aniso ").Append(PsQuote(SelectedValue(_cmbAniso)));
                sb.Append(" -MotionBlur ").Append(PsQuote(_chkDisableMotionBlur.Checked ? "false" : "true"));
                sb.Append(" -RtDynamicShadows ").Append(PsQuote(_chkDisableRtShadows.Checked ? "false" : "true"));
            }

            string slDir = _txtStreamlineDir.Text.Trim();
            if (!string.IsNullOrEmpty(slDir))
            {
                sb.Append(" -StreamlineDir ").Append(PsQuote(slDir));
            }

            if (!_chkZeroShadow.Checked) sb.Append(" -NoZeroShadow");
            if (_chkZeroShadow.Checked && SelectedValue(_cmbConstMode) == "port") sb.Append(" -PortConstants");
            if (!_chkUploadQueue.Checked) sb.Append(" -NoUploadQueue");
            if (!_chkNarrowBarriers.Checked) sb.Append(" -NoNarrowBarriers");
            if (!_chkFixWaterBlocks.Checked) sb.Append(" -KeepWaterLight");
            if (!_chkMonitor.Checked) sb.Append(" -NoMonitor");
            if (_chkSkipPreflight.Checked) sb.Append(" -SkipPreflight");
            if (prepareOnly) sb.Append(" -PrepareOnly");
            else if (_chkNoPrepare.Checked) sb.Append(" -NoPrepare");

            Dictionary<string, string> more = BuildMoreDictionary(isSeriesS);
            if (more.Count > 0)
            {
                sb.Append(" -More @{");
                bool first = true;
                foreach (KeyValuePair<string, string> kv in more)
                {
                    if (!first) sb.Append("; ");
                    first = false;
                    sb.Append(kv.Key).Append("=").Append(PsQuote(kv.Value));
                }
                sb.Append("}");
            }

            return sb.ToString();
        }

        private Dictionary<string, string> BuildMoreDictionary(bool isSeriesS)
        {
            Dictionary<string, string> more = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);

            if (!isSeriesS && SelectedValue(_cmbDlss) != "off")
            {
                string preset = SelectedValue(_cmbDlssPreset);
                if (!string.IsNullOrEmpty(preset) && preset != "k")
                {
                    more["VICTORY_DLSS_PRESET"] = preset;
                }
            }

            string adaptive = SelectedValue(_cmbAdaptiveMips);
            if (adaptive != "auto")
            {
                more["VICTORY_ADAPTIVE_MIPS"] = adaptive;
            }

            string waitMs = SelectedValue(_cmbPipelineWait);
            if (waitMs != "120")
            {
                more["VICTORY_PIPELINE_WAIT_MS"] = waitMs;
            }

            string amb = (_trkAmbient.Value / 100.0).ToString("0.00", CultureInfo.InvariantCulture);
            if (_trkAmbient.Value != 80) more["VICTORY_AMBIENT"] = amb;

            string ambAir = (_trkAmbientAir.Value / 100.0).ToString("0.00", CultureInfo.InvariantCulture);
            if (_trkAmbientAir.Value != 50) more["VICTORY_AMBIENT_AIR"] = ambAir;

            if (!_chkAmbientSpecular.Checked) more["VICTORY_AMBIENT_SPECULAR"] = "0";
            if (!_chkBvhMiss.Checked) more["VICTORY_BVH_MISS"] = "0";
            if (!_chkNanScrub.Checked) more["VICTORY_NAN_SCRUB"] = "0";

            string extra = _txtExtraEnv.Text ?? "";
            foreach (string rawLine in extra.Split(new char[] { '\r', '\n' }, StringSplitOptions.RemoveEmptyEntries))
            {
                string line = rawLine.Trim();
                if (line.Length == 0 || line.StartsWith("#")) continue;
                int eq = line.IndexOf('=');
                if (eq <= 0) continue;
                string k = line.Substring(0, eq).Trim();
                string v = line.Substring(eq + 1).Trim();
                if (Regex.IsMatch(k, @"^[A-Za-z_][A-Za-z0-9_]*$"))
                {
                    more[k] = v;
                }
            }

            return more;
        }

        private void UpdateCommandPreview()
        {
            _txtCmdPreview.Text = BuildPowerShellCommand(false);
        }

        private void LaunchGame(bool prepareOnly)
        {
            SaveToStore();

            string gameDir = _txtGameDir.Text.Trim();
            if (string.IsNullOrEmpty(gameDir) || (!Directory.Exists(gameDir) && !File.Exists(gameDir)))
            {
                MessageBox.Show(this,
                    "请先在“画面与画质设置”中选择有效的游戏目录或游戏可执行文件 (.exe)。",
                    "缺少游戏路径",
                    MessageBoxButtons.OK,
                    MessageBoxIcon.Warning);
                SwitchPage(0);
                _txtGameDir.Focus();
                return;
            }

            if (!File.Exists(_launcherScript))
            {
                MessageBox.Show(this,
                    "未找到启动脚本：\n" + _launcherScript + "\n请确认启动器位于 niege6 仓库目录或 target\\launcher 目录下。",
                    "缺少启动脚本",
                    MessageBoxButtons.OK,
                    MessageBoxIcon.Error);
                return;
            }

            string build = SelectedValue(_cmbBuild);
            string victoryExe = Path.Combine(_repoRoot, @"target\" + build + @"\victory.exe");
            if (!File.Exists(victoryExe))
            {
                DialogResult res = MessageBox.Show(this,
                    string.Format("未检测到编译产物：target\\{0}\\victory.exe\n请先在装有 Rust 的机器上运行：cargo build --release -p victory\n\n是否仍要打开终端查看脚本输出？", build),
                    "未找到 victory.exe",
                    MessageBoxButtons.YesNo,
                    MessageBoxIcon.Warning);
                if (res != DialogResult.Yes) return;
            }

            string psCmd = BuildPowerShellCommand(prepareOnly);
            string wrapped = string.Format(
                "$Host.UI.RawUI.WindowTitle = 'Niege6 Runtime Console'; Set-Location -LiteralPath {0}; {1}",
                PsQuote(_repoRoot),
                psCmd);
            string encoded = Convert.ToBase64String(Encoding.Unicode.GetBytes(wrapped));

            string psExe = FindPowerShellExe();
            ProcessStartInfo psi = new ProcessStartInfo();
            psi.FileName = psExe;
            psi.Arguments = "-NoProfile -ExecutionPolicy Bypass -NoExit -EncodedCommand " + encoded;
            psi.WorkingDirectory = _repoRoot;
            psi.UseShellExecute = true;

            try
            {
                Process.Start(psi);
                _lblFooterHint.Text = prepareOnly
                    ? "已在独立控制台启动着色器翻译与管线预热..."
                    : "已传参启动游戏！如需调整参数可随时回到本窗口修改。";
                _lblFooterHint.ForeColor = Theme.StatusOk;
            }
            catch (Exception ex)
            {
                MessageBox.Show(this, "启动失败：" + ex.Message, "错误", MessageBoxButtons.OK, MessageBoxIcon.Error);
            }
        }

        private void RunDlssCheck()
        {
            string build = SelectedValue(_cmbBuild);
            string victoryExe = Path.Combine(_repoRoot, @"target\" + build + @"\victory.exe");
            if (!File.Exists(victoryExe))
            {
                MessageBox.Show(this,
                    string.Format("未找到 {0}，请先编译项目后再运行 DLSS 设备检测。", victoryExe),
                    "无法运行检测",
                    MessageBoxButtons.OK,
                    MessageBoxIcon.Information);
                return;
            }
            string slDir = _txtStreamlineDir.Text.Trim();
            string envPrefix = string.IsNullOrEmpty(slDir) ? "" : ("$env:VICTORY_STREAMLINE_DIR = " + PsQuote(slDir) + "; ");
            string cmd = envPrefix + "& " + PsQuote(victoryExe) + " upscaler-check --device";
            string encoded = Convert.ToBase64String(Encoding.Unicode.GetBytes(cmd));
            ProcessStartInfo psi = new ProcessStartInfo(FindPowerShellExe(), "-NoProfile -NoExit -EncodedCommand " + encoded);
            psi.UseShellExecute = true;
            Process.Start(psi);
        }

        private void OpenFolder(string path)
        {
            try
            {
                Directory.CreateDirectory(path);
                Process.Start(new ProcessStartInfo("explorer.exe", "\"" + path + "\"") { UseShellExecute = true });
            }
            catch (Exception ex)
            {
                MessageBox.Show(this, "无法打开目录：" + ex.Message, "提示", MessageBoxButtons.OK, MessageBoxIcon.Warning);
            }
        }

        private static string FindPowerShellExe()
        {
            string pathEnv = Environment.GetEnvironmentVariable("PATH") ?? "";
            foreach (string dir in pathEnv.Split(';'))
            {
                if (string.IsNullOrEmpty(dir)) continue;
                try
                {
                    string pwsh = Path.Combine(dir.Trim(), "pwsh.exe");
                    if (File.Exists(pwsh)) return pwsh;
                }
                catch { }
            }
            return "powershell.exe";
        }

        private static string PsQuote(string value)
        {
            return "'" + (value ?? "").Replace("'", "''") + "'";
        }

        private static string SelectedValue(ComboBox cb)
        {
            OptionItem item = cb.SelectedItem as OptionItem;
            return item != null ? item.Value : "";
        }

        private static void SelectCombo(ComboBox cb, string value)
        {
            for (int i = 0; i < cb.Items.Count; i++)
            {
                OptionItem item = cb.Items[i] as OptionItem;
                if (item != null && string.Equals(item.Value, value, StringComparison.OrdinalIgnoreCase))
                {
                    cb.SelectedIndex = i;
                    return;
                }
            }
            if (cb.Items.Count > 0) cb.SelectedIndex = 0;
        }

        private static int Clamp(int v, int min, int max)
        {
            return v < min ? min : (v > max ? max : v);
        }

        public void CapturePagesForVerification(string outDir)
        {
            Directory.CreateDirectory(outDir);
            string[] names = new string[] { "page1_graphics.png", "page2_performance.png", "page3_visual.png", "page4_advanced.png" };
            for (int i = 0; i < _pages.Count && i < names.Length; i++)
            {
                SwitchPage(i);
                Application.DoEvents();
                Refresh();
                Application.DoEvents();
                using (Bitmap bmp = new Bitmap(Width, Height))
                {
                    using (Graphics g = Graphics.FromImage(bmp))
                    {
                        IntPtr hdc = g.GetHdc();
                        try
                        {
                            if (!Native.PrintWindow(Handle, hdc, 2))
                            {
                                Native.PrintWindow(Handle, hdc, 0);
                            }
                        }
                        finally
                        {
                            g.ReleaseHdc(hdc);
                        }
                    }
                    bmp.Save(Path.Combine(outDir, names[i]), ImageFormat.Png);
                }
            }
            // Test all presets and dump commands for syntax verification without mutating user ini at end
            StringBuilder dump = new StringBuilder();
            string[] presets = new string[] { "quality", "balanced", "performance", "seriess" };
            foreach (string preset in presets)
            {
                ApplyPreset(preset);
                dump.AppendLine("# preset=" + preset);
                dump.AppendLine(BuildPowerShellCommand(false));
            }
            ApplyPreset("balanced");
            File.WriteAllText(Path.Combine(outDir, "commands.ps1"), dump.ToString(), new UTF8Encoding(false));
        }
    }

    static class Program
    {
        [STAThread]
        static void Main(string[] args)
        {
            string screenshotDir = null;
            for (int i = 0; i < args.Length - 1; i++)
            {
                if (string.Equals(args[i], "--screenshot-pages", StringComparison.OrdinalIgnoreCase))
                {
                    screenshotDir = args[i + 1];
                }
            }

            try
            {
                Native.EnableDpiAwareness();
                Application.EnableVisualStyles();
                Application.SetCompatibleTextRenderingDefault(false);

                MainForm form = new MainForm(!string.IsNullOrEmpty(screenshotDir));
                if (!string.IsNullOrEmpty(screenshotDir))
                {
                    form.Shown += delegate
                    {
                        Timer t = new Timer();
                        t.Interval = 300;
                        t.Tick += delegate
                        {
                            t.Stop();
                            form.CapturePagesForVerification(screenshotDir);
                            form.Close();
                        };
                        t.Start();
                    };
                }
                Application.Run(form);
            }
            catch (Exception ex)
            {
                string detail = ex.GetType().FullName + ": " + ex.Message + "\r\n" + ex.StackTrace;
                if (ex.InnerException != null)
                {
                    detail += "\r\n--- Inner ---\r\n" + ex.InnerException.GetType().FullName + ": " + ex.InnerException.Message + "\r\n" + ex.InnerException.StackTrace;
                }
                try
                {
                    Directory.CreateDirectory(ConfigStore.Dir);
                    File.WriteAllText(Path.Combine(ConfigStore.Dir, "niege6-launcher-crash.log"), detail, new UTF8Encoding(false));
                }
                catch { }
                if (!string.IsNullOrEmpty(screenshotDir))
                {
                    try
                    {
                        Directory.CreateDirectory(screenshotDir);
                        File.WriteAllText(Path.Combine(screenshotDir, "crash.log"), detail, new UTF8Encoding(false));
                    }
                    catch { }
                    Console.Error.WriteLine(detail);
                    Environment.ExitCode = 1;
                }
                else
                {
                    MessageBox.Show("启动器初始化异常：\n\n" + detail, "Niege6 Launcher 错误", MessageBoxButtons.OK, MessageBoxIcon.Error);
                }
            }
        }
    }
}
