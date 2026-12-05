using DlaDotnetTools;
using Xunit;

namespace DlaDotnet.Tests
{
    public class SkeletonTests
    {
        [Fact]
        public void The_helper_names_its_two_commands()
        {
            Assert.Contains("heap", Program.Usage);
            Assert.Contains("alloc", Program.Usage);
        }

        [Fact]
        public void The_helper_refuses_without_a_command()
        {
            Assert.Equal(2, Program.Main(new string[0]));
        }

        [Fact]
        public void The_agent_assembly_is_named_DlaAgent()
        {
            var hook = System.Type.GetType("StartupHook, DlaAgent");
            Assert.NotNull(hook);
            Assert.NotNull(hook!.GetMethod("Initialize"));
        }
    }
}
