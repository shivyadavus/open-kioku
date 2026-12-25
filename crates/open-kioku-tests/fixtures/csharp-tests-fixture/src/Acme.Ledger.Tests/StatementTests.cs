using Xunit;

namespace Acme.Ledger.Tests;

public sealed class StatementTests
{
    [Fact]
    public void CloseReturnsTheBalance()
    {
        var statement = new Statement();
        Assert.Equal(7m, statement.Close(7m));
    }
}
